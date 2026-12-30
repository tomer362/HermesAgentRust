//! Session-scoped interactive context for real MCP client sessions.
//!
//! [`SessionInteractiveContext`] carries the prompt surfaces (clarify + approval), session id,
//! progress hook, cancellation token and optional host/UI registry for one turn/session.
//! [`CallContextSlot`] binds that context for the duration of one tool call so shared
//! per-profile MCP connections route server-initiated sampling/elicitation to the active turn.
//! [`SessionSamplingHandler`] wraps the model-backed sampling loop (falling back to the host
//! registry only when no model route is configured) and [`SessionElicitationHandler`] routes
//! forms through clarify/approval, host cards, or fail-closed decline when nobody can answer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use hermes_contracts::SessionId;
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, ApprovalScope, PromptChoice};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::audit::append_interactive_audit;
use super::client::McpError;
use super::content::sanitize_error;
use super::elicitation_form::{ElicitationConfig, FormOutcome, ask_form};
use super::host::{HostElicitationHandler, HostInteractiveRegistry, HostSamplingHandler};
use super::interactive::{
    ElicitationAction, ElicitationHandler, ElicitationRequest, ElicitationResponse,
    ProgressHandler, ProgressUpdate, SamplingHandler, SamplingRequest, SamplingResponse,
    format_elicitation_summary, validate_elicitation_content,
};
use super::sampling::{ModelSamplingHandler, SamplingCallContext, SamplingConfig, SamplingMetrics};
use super::url_elicitation::{
    BrowserOpener, UrlCompletionOutcome, UrlElicitationOpenRequest, UrlElicitationTracker,
    elicitation_url_host, validate_elicitation_url,
};
use crate::clarify::ClarifyPrompt;

/// Mutable per-turn/session interactive surfaces and hooks.
#[derive(Default)]
pub struct SessionInteractiveContext {
    session_id: Mutex<Option<SessionId>>,
    clarify: Mutex<Option<Arc<dyn ClarifyPrompt>>>,
    approval: Mutex<Option<Arc<dyn ApprovalPrompt>>>,
    progress: Mutex<Option<Arc<dyn ProgressHandler>>>,
    host_registry: Mutex<Option<Arc<HostInteractiveRegistry>>>,
    browser_opener: Mutex<Option<Arc<dyn BrowserOpener>>>,
    cancel: Mutex<Option<CancellationToken>>,
}

impl SessionInteractiveContext {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_session_id(&self, session_id: &str) {
        if let Ok(id) = session_id.parse::<SessionId>() {
            *self
                .session_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(id);
        }
    }

    pub fn session_id(&self) -> Option<SessionId> {
        self.session_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_clarify(&self, prompt: Arc<dyn ClarifyPrompt>) {
        *self.clarify.lock().unwrap_or_else(PoisonError::into_inner) = Some(prompt);
    }

    pub fn clarify(&self) -> Option<Arc<dyn ClarifyPrompt>> {
        self.clarify
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_approval(&self, prompt: Arc<dyn ApprovalPrompt>) {
        *self.approval.lock().unwrap_or_else(PoisonError::into_inner) = Some(prompt);
    }

    pub fn approval(&self) -> Option<Arc<dyn ApprovalPrompt>> {
        self.approval
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_progress(&self, handler: Arc<dyn ProgressHandler>) {
        *self.progress.lock().unwrap_or_else(PoisonError::into_inner) = Some(handler);
    }

    pub fn progress(&self) -> Option<Arc<dyn ProgressHandler>> {
        self.progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_host_registry(&self, registry: Arc<HostInteractiveRegistry>) {
        *self
            .host_registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(registry);
    }

    pub fn host_registry(&self) -> Option<Arc<HostInteractiveRegistry>> {
        self.host_registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Optional browser opener/consent seam for URL-mode elicitation (overrides the handler's
    /// configured opener when present).
    pub fn set_browser_opener(&self, opener: Arc<dyn BrowserOpener>) {
        *self
            .browser_opener
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(opener);
    }

    pub fn browser_opener(&self) -> Option<Arc<dyn BrowserOpener>> {
        self.browser_opener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_cancel(&self, cancel: Option<CancellationToken>) {
        *self.cancel.lock().unwrap_or_else(PoisonError::into_inner) = cancel;
    }

    pub fn cancel(&self) -> Option<CancellationToken> {
        self.cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Per-connection slot holding the currently executing tool call's interactive context.
#[derive(Default)]
pub struct CallContextSlot {
    current: Mutex<Option<Arc<SessionInteractiveContext>>>,
}

impl CallContextSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn current(&self) -> Option<Arc<SessionInteractiveContext>> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn enter(
        self: &Arc<Self>,
        context: Option<Arc<SessionInteractiveContext>>,
    ) -> CallContextGuard {
        let previous = std::mem::replace(
            &mut *self.current.lock().unwrap_or_else(PoisonError::into_inner),
            context,
        );
        CallContextGuard {
            slot: Arc::clone(self),
            previous,
        }
    }
}

/// Restores the previous [`CallContextSlot`] value when a tool call ends.
pub struct CallContextGuard {
    slot: Arc<CallContextSlot>,
    previous: Option<Arc<SessionInteractiveContext>>,
}

impl Drop for CallContextGuard {
    fn drop(&mut self) {
        *self
            .slot
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self.previous.take();
    }
}

/// Routes incoming MCP progress notifications to the active call context's progress hook.
pub struct ContextProgressHandler {
    slot: Arc<CallContextSlot>,
}

impl ContextProgressHandler {
    pub fn new(slot: Arc<CallContextSlot>) -> Self {
        Self { slot }
    }
}

impl ProgressHandler for ContextProgressHandler {
    fn on_progress(&self, update: &ProgressUpdate) {
        if let Some(context) = self.slot.current()
            && let Some(handler) = context.progress()
        {
            handler.on_progress(update);
        }
    }
}

/// Session sampling handler: the model sampling loop plus host/registry fallback when the
/// profile has no model route configured and the host registry can answer.
pub struct SessionSamplingHandler {
    server_name: String,
    model: ModelSamplingHandler,
    slot: Arc<CallContextSlot>,
    audit_root: Option<PathBuf>,
}

impl SessionSamplingHandler {
    pub fn new(
        server_name: impl Into<String>,
        profile_root: impl Into<PathBuf>,
        config: SamplingConfig,
        slot: Arc<CallContextSlot>,
    ) -> Self {
        let server_name = server_name.into();
        let root = profile_root.into();
        let model_slot = Arc::clone(&slot);
        let model = ModelSamplingHandler::new(server_name.clone(), root.clone(), config)
            .with_call_context(Arc::new(move || {
                model_slot.current().map(|context| SamplingCallContext {
                    session_id: context.session_id().map(|id| id.to_string()),
                    cancel: context.cancel(),
                })
            }));
        Self {
            server_name,
            model,
            slot,
            audit_root: Some(root),
        }
    }

    pub fn model_handler(&self) -> &ModelSamplingHandler {
        &self.model
    }

    pub fn metrics(&self) -> SamplingMetrics {
        self.model.metrics()
    }
}

#[async_trait]
impl SamplingHandler for SessionSamplingHandler {
    fn sampling_capability(&self) -> Value {
        self.model.sampling_capability()
    }

    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        match self.model.create_message(request.clone()).await {
            Ok(response) => Ok(response),
            Err(error) if sampling_model_unavailable(&error) => {
                let context = self.slot.current();
                let Some(registry) = context.as_ref().and_then(|context| context.host_registry())
                else {
                    return Err(error);
                };
                let timeout = self.model.config().timeout;
                let cancel = context.as_ref().and_then(|context| context.cancel());
                let session_id = context
                    .as_ref()
                    .and_then(|context| context.session_id())
                    .map(|id| id.to_string());
                let fallback = HostSamplingHandler::new(self.server_name.clone(), registry)
                    .with_timeout(timeout)
                    .with_rate_limit(self.model.config().max_rpm);
                let timed = tokio::time::timeout(timeout, fallback.create_message(request));
                let result = match cancel {
                    Some(cancel) => tokio::select! {
                        biased;
                        () = cancel.cancelled() => Err(McpError::Rpc {
                            code: -32603,
                            message: format!(
                                "Sampling host request cancelled for server '{}'",
                                self.server_name
                            ),
                            data: None,
                        }),
                        outcome = timed => host_sampling_outcome(&self.server_name, timeout, outcome),
                    },
                    None => host_sampling_outcome(&self.server_name, timeout, timed.await),
                };
                match &result {
                    Ok(_) => append_interactive_audit(
                        self.audit_root.as_deref(),
                        session_id.as_deref(),
                        "sampling",
                        &self.server_name,
                        "ok",
                        "mode=host",
                    ),
                    Err(error) => append_interactive_audit(
                        self.audit_root.as_deref(),
                        session_id.as_deref(),
                        "sampling",
                        &self.server_name,
                        "error",
                        &format!("mode=host error={}", sanitize_error(&error.to_string())),
                    ),
                }
                result
            }
            Err(error) => Err(error),
        }
    }
}

fn host_sampling_outcome(
    server_name: &str,
    timeout: std::time::Duration,
    outcome: Result<Result<SamplingResponse, McpError>, tokio::time::error::Elapsed>,
) -> Result<SamplingResponse, McpError> {
    match outcome {
        Ok(result) => result,
        Err(_) => Err(McpError::Rpc {
            code: -32603,
            message: format!(
                "Sampling host request timed out after {:.1}s for server '{server_name}'",
                timeout.as_secs_f64()
            ),
            data: None,
        }),
    }
}

fn sampling_model_unavailable(error: &McpError) -> bool {
    matches!(
        error,
        McpError::Rpc {
            data: Some(data),
            ..
        } if data.get("unavailable").and_then(Value::as_bool) == Some(true)
    )
}

/// Elicitation counters (mirrors upstream `ElicitationHandler.metrics` plus cancellation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElicitationMetrics {
    pub requests: u64,
    pub accepted: u64,
    pub declined: u64,
    pub cancelled: u64,
    pub errors: u64,
}

struct ElicitationCounters {
    requests: AtomicU64,
    accepted: AtomicU64,
    declined: AtomicU64,
    cancelled: AtomicU64,
    errors: AtomicU64,
}

impl ElicitationCounters {
    fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            declined: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> ElicitationMetrics {
        ElicitationMetrics {
            requests: self.requests.load(Ordering::SeqCst),
            accepted: self.accepted.load(Ordering::SeqCst),
            declined: self.declined.load(Ordering::SeqCst),
            cancelled: self.cancelled.load(Ordering::SeqCst),
            errors: self.errors.load(Ordering::SeqCst),
        }
    }
}

/// Session elicitation handler: form prompts through clarify, consent through approval, host
/// registry failover, timeout/redaction/audit guardrails.
pub struct SessionElicitationHandler {
    server_name: String,
    config: ElicitationConfig,
    slot: Arc<CallContextSlot>,
    counters: ElicitationCounters,
    audit_root: Option<PathBuf>,
    browser_opener: Option<Arc<dyn BrowserOpener>>,
    url_tracker: Arc<UrlElicitationTracker>,
}

impl SessionElicitationHandler {
    pub fn new(
        server_name: impl Into<String>,
        profile_root: impl Into<PathBuf>,
        config: ElicitationConfig,
        slot: Arc<CallContextSlot>,
    ) -> Self {
        let root = profile_root.into();
        Self {
            server_name: server_name.into(),
            config,
            slot,
            counters: ElicitationCounters::new(),
            audit_root: Some(root),
            browser_opener: None,
            url_tracker: UrlElicitationTracker::new(),
        }
    }

    pub fn with_audit_root(mut self, root: Option<PathBuf>) -> Self {
        self.audit_root = root;
        self
    }

    /// Attach the safe browser-open/consent seam and advertise URL-mode capability.
    pub fn with_browser_opener(mut self, opener: Arc<dyn BrowserOpener>) -> Self {
        self.browser_opener = Some(opener);
        self
    }

    pub fn url_elicitation_tracker(&self) -> Arc<UrlElicitationTracker> {
        Arc::clone(&self.url_tracker)
    }

    /// Bounded wait used by tests/embedders after a URL elicitation was accepted.
    pub async fn wait_for_url_completion(
        &self,
        elicitation_id: &str,
        timeout: std::time::Duration,
    ) -> UrlCompletionOutcome {
        self.url_tracker
            .wait_for_completion(elicitation_id, timeout)
            .await
    }

    fn url_decline(
        &self,
        session_id: Option<&str>,
        surface: &str,
        reason: &str,
    ) -> ElicitationResponse {
        self.counters.declined.fetch_add(1, Ordering::SeqCst);
        self.audit(
            session_id,
            "declined",
            &format!("mode=url surface={surface} action=decline reason={reason}"),
        );
        ElicitationResponse::decline()
    }

    fn url_accept(
        &self,
        session_id: Option<&str>,
        surface: &str,
        host: &str,
    ) -> ElicitationResponse {
        self.counters.accepted.fetch_add(1, Ordering::SeqCst);
        self.audit(
            session_id,
            "accepted",
            &format!(
                "mode=url surface={surface} host={} action=accept",
                sanitize_error(host)
            ),
        );
        ElicitationResponse::accept_url()
    }

    pub fn metrics(&self) -> ElicitationMetrics {
        self.counters.snapshot()
    }

    fn audit(&self, session_id: Option<&str>, outcome: &str, detail: &str) {
        append_interactive_audit(
            self.audit_root.as_deref(),
            session_id,
            "elicitation",
            &self.server_name,
            outcome,
            detail,
        );
    }

    fn respond_action(
        &self,
        session_id: Option<&str>,
        action: ElicitationAction,
        content: Option<&serde_json::Map<String, Value>>,
        schema: &Value,
        surface: &str,
    ) -> ElicitationResponse {
        match action {
            ElicitationAction::Accept => {
                let content = content.cloned().unwrap_or_default();
                if let Err(error) = validate_elicitation_content(schema, &content) {
                    self.counters.declined.fetch_add(1, Ordering::SeqCst);
                    self.audit(
                        session_id,
                        "declined",
                        &format!(
                            "mode=form surface={surface} action=decline reason=invalid_content error={}",
                            sanitize_error(&error.to_string())
                        ),
                    );
                    return ElicitationResponse::decline();
                }
                self.counters.accepted.fetch_add(1, Ordering::SeqCst);
                self.audit(
                    session_id,
                    "accepted",
                    &format!("mode=form surface={surface} action=accept"),
                );
                ElicitationResponse::accept(Value::Object(content))
            }
            ElicitationAction::Decline => {
                self.counters.declined.fetch_add(1, Ordering::SeqCst);
                self.audit(
                    session_id,
                    "declined",
                    &format!("mode=form surface={surface} action=decline"),
                );
                ElicitationResponse::decline()
            }
            ElicitationAction::Cancel => {
                self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
                self.counters.errors.fetch_add(1, Ordering::SeqCst);
                self.audit(
                    session_id,
                    "cancelled",
                    &format!("mode=form surface={surface} action=cancel"),
                );
                ElicitationResponse::cancel()
            }
        }
    }

    fn timeout_response(&self, session_id: Option<&str>, surface: &str) -> ElicitationResponse {
        self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
        self.counters.errors.fetch_add(1, Ordering::SeqCst);
        self.audit(
            session_id,
            "timeout",
            &format!("mode=form surface={surface} action=cancel"),
        );
        ElicitationResponse::cancel()
    }

    fn decline_with_error(
        &self,
        session_id: Option<&str>,
        surface: &str,
        detail: &str,
    ) -> ElicitationResponse {
        self.counters.declined.fetch_add(1, Ordering::SeqCst);
        self.counters.errors.fetch_add(1, Ordering::SeqCst);
        self.audit(
            session_id,
            "declined",
            &format!("mode=form surface={surface} action=decline {detail}"),
        );
        ElicitationResponse::decline()
    }
}

impl SessionElicitationHandler {
    async fn elicit_url(
        &self,
        request: &ElicitationRequest,
        context: Option<&Arc<SessionInteractiveContext>>,
        session: Option<&str>,
    ) -> Result<ElicitationResponse, McpError> {
        let opener = context
            .and_then(|context| context.browser_opener())
            .or_else(|| self.browser_opener.clone());
        let Some(opener) = opener else {
            return Ok(self.url_decline(session, "none", "url_mode_unsupported"));
        };
        if !opener.available() {
            return Ok(self.url_decline(session, "none", "browser_unavailable"));
        }
        let Some(elicitation_id) = request
            .elicitation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Ok(self.url_decline(session, "none", "missing_elicitation_id"));
        };
        let raw_url = request.url.as_deref().unwrap_or("");
        let url = match validate_elicitation_url(raw_url) {
            Ok(url) => url,
            Err(_) => return Ok(self.url_decline(session, "none", "invalid_url")),
        };
        let host = match elicitation_url_host(&url) {
            Ok(host) => host,
            Err(_) => return Ok(self.url_decline(session, "none", "invalid_url")),
        };
        let message = sanitize_error(&request.message);
        let message: String = message.chars().take(2_000).collect();

        let mut surface = "opener";
        if let Some(approval) = context.and_then(|context| context.approval())
            && let Some(session_id) = context.and_then(|context| context.session_id())
        {
            let description: String =
                format!("{message}\n\nOpen this URL in your browser:\n{url}\nTarget host: {host}")
                    .chars()
                    .take(4_096)
                    .collect();
            let question = ApprovalRequest {
                tool_name: "mcp_elicitation_url",
                description: &description,
                scope: ApprovalScope::Once,
            };
            let outcome =
                tokio::time::timeout(self.config.timeout, approval.ask(&session_id, &question))
                    .await;
            match outcome {
                Err(_) | Ok(PromptChoice::TimedOut) => {
                    self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
                    self.counters.errors.fetch_add(1, Ordering::SeqCst);
                    self.audit(
                        session,
                        "timeout",
                        "mode=url surface=approval action=cancel",
                    );
                    return Ok(ElicitationResponse::cancel());
                }
                Ok(PromptChoice::Deny | PromptChoice::Unavailable) => {
                    return Ok(self.url_decline(session, "approval", "user_denied"));
                }
                Ok(PromptChoice::Once | PromptChoice::Session | PromptChoice::Always) => {
                    surface = "approval";
                }
            }
        } else if !opener.presents_consent() {
            return Ok(self.url_decline(session, "none", "no_consent_surface"));
        }

        let open_request = UrlElicitationOpenRequest {
            server_name: self.server_name.clone(),
            message: message.clone(),
            url: url.clone(),
            host: host.clone(),
            elicitation_id: elicitation_id.to_owned(),
        };
        match opener.open(&open_request) {
            Ok(true) => {}
            Ok(false) => return Ok(self.url_decline(session, surface, "user_declined")),
            Err(error) => {
                let detail = format!(
                    "mode=url surface={surface} action=decline reason=browser_error error={}",
                    sanitize_error(&error)
                );
                self.counters.declined.fetch_add(1, Ordering::SeqCst);
                self.counters.errors.fetch_add(1, Ordering::SeqCst);
                self.audit(session, "declined", &detail);
                return Ok(ElicitationResponse::decline());
            }
        }
        if !self.url_tracker.expect(elicitation_id) {
            return Ok(self.url_decline(session, surface, "tracker_unavailable"));
        }
        let tracker = Arc::clone(&self.url_tracker);
        let audit_root = self.audit_root.clone();
        let server_name = self.server_name.clone();
        let session_id = session.map(str::to_owned);
        let id = elicitation_id.to_owned();
        let timeout = self.config.timeout;
        tokio::spawn(async move {
            let outcome = tracker.wait_for_completion(&id, timeout).await;
            match outcome {
                UrlCompletionOutcome::Completed => append_interactive_audit(
                    audit_root.as_deref(),
                    session_id.as_deref(),
                    "elicitation",
                    &server_name,
                    "completed",
                    "mode=url action=complete",
                ),
                UrlCompletionOutcome::TimedOut => append_interactive_audit(
                    audit_root.as_deref(),
                    session_id.as_deref(),
                    "elicitation",
                    &server_name,
                    "timeout",
                    "mode=url action=timeout",
                ),
                UrlCompletionOutcome::Unknown => {}
            }
        });
        Ok(self.url_accept(session, surface, &host))
    }
}

#[async_trait]
impl ElicitationHandler for SessionElicitationHandler {
    fn elicitation_capability(&self) -> Value {
        if self.browser_opener.is_some() {
            serde_json::json!({"form": {}, "url": {}})
        } else {
            serde_json::json!({})
        }
    }

    fn on_elicitation_complete(&self, elicitation_id: &str) {
        self.url_tracker.complete(elicitation_id);
    }

    async fn wait_for_url_completion(
        &self,
        elicitation_id: &str,
        timeout: std::time::Duration,
    ) -> UrlCompletionOutcome {
        self.url_tracker
            .wait_for_completion(elicitation_id, timeout)
            .await
    }

    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError> {
        self.counters.requests.fetch_add(1, Ordering::SeqCst);
        let context = self.slot.current();
        let session_id = context
            .as_ref()
            .and_then(|context| context.session_id())
            .map(|id| id.to_string());
        let session = session_id.as_deref();
        if request.mode == "url" {
            return self.elicit_url(&request, context.as_ref(), session).await;
        }
        if request.mode != "form" {
            return Ok(self.url_decline(session, "none", "unsupported_mode"));
        }
        let message = sanitize_error(&request.message);
        let message: String = message.chars().take(2_000).collect();
        let schema = request.requested_schema.clone();

        let clarify = context.as_ref().and_then(|context| context.clarify());
        if let Some(clarify) = clarify {
            let outcome = tokio::time::timeout(
                self.config.timeout,
                ask_form(clarify.as_ref(), &self.server_name, &message, &schema),
            )
            .await;
            return Ok(match outcome {
                Err(_) => self.timeout_response(session, "clarify"),
                Ok(FormOutcome { action, content }) => {
                    self.respond_action(session, action, content.as_ref(), &schema, "clarify")
                }
            });
        }

        let approval = context.as_ref().and_then(|context| context.approval());
        if let (Some(approval), Some(session_id)) = (
            approval,
            context.as_ref().and_then(|context| context.session_id()),
        ) {
            let summary = sanitize_error(&format_elicitation_summary(&request, &self.server_name));
            let description: String = format!("{message}\n\n{summary}")
                .chars()
                .take(2_000)
                .collect();
            let question = ApprovalRequest {
                tool_name: "mcp_elicitation",
                description: &description,
                scope: ApprovalScope::Once,
            };
            let outcome =
                tokio::time::timeout(self.config.timeout, approval.ask(&session_id, &question))
                    .await;
            return Ok(match outcome {
                Err(_) => self.timeout_response(session, "approval"),
                Ok(PromptChoice::TimedOut) => self.timeout_response(session, "approval"),
                Ok(PromptChoice::Once | PromptChoice::Session | PromptChoice::Always) => {
                    match request.safe_consent_content() {
                        Some(content) => {
                            let content = content.as_object().cloned().unwrap_or_default();
                            self.respond_action(
                                session,
                                ElicitationAction::Accept,
                                Some(&content),
                                &schema,
                                "approval",
                            )
                        }
                        None => {
                            self.counters.declined.fetch_add(1, Ordering::SeqCst);
                            self.audit(
                                session,
                                "declined",
                                "mode=form surface=approval action=decline reason=unsupported_form",
                            );
                            ElicitationResponse::decline()
                        }
                    }
                }
                Ok(PromptChoice::Deny | PromptChoice::Unavailable) => {
                    self.counters.declined.fetch_add(1, Ordering::SeqCst);
                    self.audit(
                        session,
                        "declined",
                        "mode=form surface=approval action=decline",
                    );
                    ElicitationResponse::decline()
                }
            });
        }

        if let Some(registry) = context.as_ref().and_then(|context| context.host_registry()) {
            let handler = HostElicitationHandler::new(self.server_name.clone(), registry);
            let outcome =
                tokio::time::timeout(self.config.timeout, handler.elicit(request.clone())).await;
            return Ok(match outcome {
                Err(_) => self.timeout_response(session, "host"),
                Ok(Err(error)) => self.decline_with_error(
                    session,
                    "host",
                    &format!("error={}", sanitize_error(&error.to_string())),
                ),
                Ok(Ok(response)) => match response.action {
                    ElicitationAction::Accept => {
                        let content = response.content.clone().unwrap_or_default();
                        self.respond_action(
                            session,
                            ElicitationAction::Accept,
                            Some(&content),
                            &schema,
                            "host",
                        )
                    }
                    ElicitationAction::Decline => {
                        self.counters.declined.fetch_add(1, Ordering::SeqCst);
                        self.audit(session, "declined", "mode=form surface=host action=decline");
                        response
                    }
                    ElicitationAction::Cancel => {
                        self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
                        self.counters.errors.fetch_add(1, Ordering::SeqCst);
                        self.audit(session, "cancelled", "mode=form surface=host action=cancel");
                        response
                    }
                },
            });
        }

        self.counters.declined.fetch_add(1, Ordering::SeqCst);
        self.audit(
            session,
            "declined",
            "mode=form surface=none action=decline reason=no_surface",
        );
        Ok(ElicitationResponse::decline())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clarify::{ClarifyQuestion, ClarifyReply};
    use serde_json::json;
    use std::time::Duration;

    struct ScriptedClarify {
        replies: Mutex<Vec<ClarifyReply>>,
        questions: Mutex<Vec<Vec<ClarifyQuestion>>>,
    }

    #[async_trait]
    impl ClarifyPrompt for ScriptedClarify {
        async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
            self.questions.lock().unwrap().push(questions.to_vec());
            self.replies.lock().unwrap().remove(0)
        }
    }

    fn submitted(answers: &[(&str, Option<&str>)]) -> ClarifyReply {
        ClarifyReply {
            answers: answers
                .iter()
                .map(|(qid, answer)| ((*qid).to_owned(), answer.map(str::to_owned)))
                .collect(),
            outcome: "submitted".to_owned(),
            notice: None,
        }
    }

    struct FixedApproval {
        choice: PromptChoice,
        seen: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ApprovalPrompt for FixedApproval {
        async fn ask(&self, _session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
            self.seen
                .lock()
                .unwrap()
                .push(request.description.to_owned());
            self.choice
        }
    }

    fn consent_schema() -> Value {
        json!({
            "type": "object",
            "properties": {"approved": {"type": "boolean", "description": "Approve"}},
            "required": ["approved"]
        })
    }

    #[tokio::test]
    async fn context_slot_restores_previous_context() {
        let first = SessionInteractiveContext::new();
        first.set_session_id("sess-1");
        let second = SessionInteractiveContext::new();
        second.set_session_id("sess-2");
        let slot = CallContextSlot::new();
        let outer = slot.enter(Some(Arc::clone(&first)));
        assert_eq!(
            slot.current().unwrap().session_id().unwrap().as_str(),
            "sess-1"
        );
        {
            let _inner = slot.enter(Some(Arc::clone(&second)));
            assert_eq!(
                slot.current().unwrap().session_id().unwrap().as_str(),
                "sess-2"
            );
        }
        assert_eq!(
            slot.current().unwrap().session_id().unwrap().as_str(),
            "sess-1"
        );
        drop(outer);
        assert!(slot.current().is_none());
    }

    #[tokio::test]
    async fn clarify_form_accepts_typed_content_and_audits_without_payload() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CallContextSlot::new();
        let context = SessionInteractiveContext::new();
        context.set_session_id("sess-1");
        context.set_clarify(Arc::new(ScriptedClarify {
            replies: Mutex::new(vec![submitted(&[("q0", Some("Yes"))])]),
            questions: Mutex::new(Vec::new()),
        }));
        let _guard = slot.enter(Some(Arc::clone(&context)));
        let handler = SessionElicitationHandler::new(
            "srv",
            dir.path(),
            ElicitationConfig {
                enabled: true,
                timeout: Duration::from_secs(5),
            },
            Arc::clone(&slot),
        );
        let request = ElicitationRequest::from_params(&json!({
            "mode": "form",
            "message": "Approve access? token=supersecret",
            "requestedSchema": consent_schema()
        }));
        let response = handler.elicit(request).await.unwrap();
        assert_eq!(response.action, ElicitationAction::Accept);
        assert_eq!(response.to_json()["content"], json!({"approved": true}));
        assert_eq!(
            handler.metrics(),
            ElicitationMetrics {
                requests: 1,
                accepted: 1,
                declined: 0,
                cancelled: 0,
                errors: 0,
            }
        );
        let log = std::fs::read_to_string(dir.path().join("logs/agent.log")).unwrap();
        assert!(log.contains("mcp.interactive.elicitation"));
        assert!(!log.contains("supersecret"));
    }

    #[tokio::test]
    async fn approval_surface_uses_safe_consent_and_url_declines() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CallContextSlot::new();
        let context = SessionInteractiveContext::new();
        context.set_session_id("sess-1");
        let approval = Arc::new(FixedApproval {
            choice: PromptChoice::Once,
            seen: Mutex::new(Vec::new()),
        });
        context.set_approval(Arc::clone(&approval) as Arc<dyn ApprovalPrompt>);
        let _guard = slot.enter(Some(Arc::clone(&context)));
        let handler = SessionElicitationHandler::new(
            "srv",
            dir.path(),
            ElicitationConfig::default(),
            Arc::clone(&slot),
        )
        .with_audit_root(None);
        let request = ElicitationRequest::from_params(&json!({
            "mode": "form",
            "message": "Approve access?",
            "requestedSchema": consent_schema()
        }));
        let response = handler.elicit(request).await.unwrap();
        assert_eq!(response.action, ElicitationAction::Accept);
        assert_eq!(response.to_json()["content"], json!({"approved": true}));
        assert!(
            approval.seen.lock().unwrap()[0].contains("approved"),
            "schema summary missing"
        );

        let free_form = ElicitationRequest::from_params(&json!({
            "mode": "form",
            "message": "Card?",
            "requestedSchema": {
                "type": "object",
                "properties": {"card": {"type": "string"}},
                "required": ["card"]
            }
        }));
        let response = handler.elicit(free_form).await.unwrap();
        assert_eq!(response.action, ElicitationAction::Decline);

        let url = ElicitationRequest::from_params(&json!({
            "mode": "url",
            "message": "Open",
            "url": "https://example.test/auth?token=supersecret"
        }));
        let response = handler.elicit(url).await.unwrap();
        assert_eq!(response.action, ElicitationAction::Decline);
        assert_eq!(
            approval.seen.lock().unwrap().len(),
            2,
            "URL-mode must not prompt"
        );
    }

    #[tokio::test]
    async fn no_surface_declines_and_host_registry_can_answer() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CallContextSlot::new();
        let handler = SessionElicitationHandler::new(
            "srv",
            dir.path(),
            ElicitationConfig::default(),
            Arc::clone(&slot),
        )
        .with_audit_root(None);
        let request = ElicitationRequest::from_params(&json!({
            "mode": "form",
            "message": "Approve access?",
            "requestedSchema": consent_schema()
        }));
        assert_eq!(
            handler.elicit(request.clone()).await.unwrap().action,
            ElicitationAction::Decline
        );

        let registry = HostInteractiveRegistry::new();
        let context = SessionInteractiveContext::new();
        context.set_host_registry(Arc::clone(&registry));
        let _guard = slot.enter(Some(Arc::clone(&context)));
        let task = tokio::spawn({
            let handler = Arc::new(
                SessionElicitationHandler::new(
                    "srv",
                    dir.path(),
                    ElicitationConfig::default(),
                    Arc::clone(&slot),
                )
                .with_audit_root(None),
            );
            async move { handler.elicit(request).await }
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        registry
            .respond(
                &id,
                &json!({"action": "accept", "content": {"approved": true}}),
            )
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.action, ElicitationAction::Accept);
    }

    struct UnavailableBackend;

    #[async_trait]
    impl super::super::sampling::SamplingBackend for UnavailableBackend {
        async fn generate(
            &self,
            _request: super::super::sampling::SamplingBackendRequest,
        ) -> Result<super::super::sampling::SamplingBackendReply, McpError> {
            Err(McpError::Rpc {
                code: -1,
                message: "auxiliary mcp unavailable: no provider/key configured".to_owned(),
                data: Some(json!({"unavailable": true})),
            })
        }
    }

    #[tokio::test]
    async fn session_sampling_falls_back_to_host_registry_when_model_unavailable() {
        let registry = HostInteractiveRegistry::new();
        let slot = CallContextSlot::new();
        let context = SessionInteractiveContext::new();
        context.set_host_registry(Arc::clone(&registry));
        let _guard = slot.enter(Some(Arc::clone(&context)));
        let model = ModelSamplingHandler::new("srv", PathBuf::from("."), SamplingConfig::default())
            .with_backend(Arc::new(UnavailableBackend))
            .with_audit_root(None);
        let handler = SessionSamplingHandler {
            server_name: "srv".to_owned(),
            model,
            slot: Arc::clone(&slot),
            audit_root: None,
        };
        let request = SamplingRequest::from_params(&json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
            "maxTokens": 10
        }));
        let task = tokio::spawn(async move { handler.create_message(request).await });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        registry
            .respond(
                &id,
                &json!({
                    "role": "assistant",
                    "content": {"type": "text", "text": "host answer"},
                    "model": "host-model"
                }),
            )
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.content["text"], json!("host answer"));

        // Without a host registry the model error propagates fail-closed.
        let slot = CallContextSlot::new();
        let _guard = slot.enter(Some(SessionInteractiveContext::new()));
        let model = ModelSamplingHandler::new("srv", PathBuf::from("."), SamplingConfig::default())
            .with_backend(Arc::new(UnavailableBackend))
            .with_audit_root(None);
        let handler = SessionSamplingHandler {
            server_name: "srv".to_owned(),
            model,
            slot,
            audit_root: None,
        };
        let error = handler
            .create_message(SamplingRequest::from_params(&json!({
                "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}]
            })))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unavailable"));
    }

    #[tokio::test]
    async fn elicitation_timeout_returns_cancel() {
        struct HangingClarify;
        #[async_trait]
        impl ClarifyPrompt for HangingClarify {
            async fn ask(&self, _questions: &[ClarifyQuestion]) -> ClarifyReply {
                std::future::pending::<()>().await;
                ClarifyReply::default()
            }
        }
        let slot = CallContextSlot::new();
        let context = SessionInteractiveContext::new();
        context.set_clarify(Arc::new(HangingClarify));
        let _guard = slot.enter(Some(Arc::clone(&context)));
        let handler = SessionElicitationHandler::new(
            "srv",
            PathBuf::from("."),
            ElicitationConfig {
                enabled: true,
                timeout: Duration::from_millis(10),
            },
            slot,
        )
        .with_audit_root(None);
        let response = handler
            .elicit(ElicitationRequest::from_params(&json!({
                "mode": "form",
                "message": "Approve?",
                "requestedSchema": consent_schema()
            })))
            .await
            .unwrap();
        assert_eq!(response.action, ElicitationAction::Cancel);
        let metrics = handler.metrics();
        assert_eq!(metrics.cancelled, 1);
        assert_eq!(metrics.errors, 1);
    }
}
