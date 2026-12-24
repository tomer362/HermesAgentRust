use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::SessionId;
use tokio::sync::Mutex;

use crate::{AdapterError, ApprovalDecision};

#[derive(Clone, Copy)]
pub enum ApprovalScope<'a> {
    Once,
    Session(&'a str),
    Permanent(&'a str),
}

#[derive(Clone, Copy)]
pub struct ApprovalRequest<'a> {
    pub tool_name: &'a str,
    /// Operator-facing reason supplied by the handler, with sensitive data removed.
    pub description: &'a str,
    /// The widest grant allowed and its handler-owned rule identity.
    pub scope: ApprovalScope<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptChoice {
    Once,
    Session,
    Always,
    Deny,
    TimedOut,
    Unavailable,
}

#[async_trait]
pub trait ApprovalPrompt: Send + Sync {
    /// Ask through a trusted transport. Dropping this future withdraws the request.
    async fn ask(&self, session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice;

    /// Whether the prompt enforces its own timeout (so the service must not wrap `ask`).
    fn manages_timeout(&self) -> bool {
        false
    }
}

/// Durable grants for exactly one resolved profile.
#[async_trait]
pub trait PermanentApprovals: Sync {
    async fn contains(&self, tool: &str, rule: &str) -> Result<bool, AdapterError>;
    async fn grant(&self, tool: &str, rule: &str) -> Result<(), AdapterError>;
}

enum Permanent<'a> {
    Borrowed(&'a dyn PermanentApprovals),
    Shared(Arc<dyn PermanentApprovals + Send + Sync>),
}

impl Permanent<'_> {
    fn store(&self) -> &dyn PermanentApprovals {
        match self {
            Self::Borrowed(store) => *store,
            Self::Shared(store) => store.as_ref(),
        }
    }
}

/// In-memory grants for one live conversation in one profile. The host drops
/// this instance when that conversation closes, even if its transcript survives.
pub struct SessionApprovals<'a> {
    session: SessionId,
    timeout: Duration,
    grants: Mutex<HashMap<String, HashSet<String>>>,
    permanent: Option<Permanent<'a>>,
}

impl<'a> SessionApprovals<'a> {
    pub fn new(session: SessionId, timeout: Duration) -> Self {
        Self {
            session,
            timeout,
            grants: Mutex::default(),
            permanent: None,
        }
    }

    pub fn with_permanent_grants(mut self, store: &'a dyn PermanentApprovals) -> Self {
        self.permanent = Some(Permanent::Borrowed(store));
        self
    }

    /// Bind to a permanent store the service co-owns, so it needs no borrow.
    pub fn with_shared_grants(
        session: SessionId,
        timeout: Duration,
        store: Arc<dyn PermanentApprovals + Send + Sync>,
    ) -> SessionApprovals<'static> {
        SessionApprovals {
            session,
            timeout,
            grants: Mutex::default(),
            permanent: Some(Permanent::Shared(store)),
        }
    }

    pub async fn decide(
        &self,
        session: &SessionId,
        request: &ApprovalRequest<'_>,
        prompt: Option<&dyn ApprovalPrompt>,
    ) -> ApprovalDecision {
        if session != &self.session {
            return ApprovalDecision::Unavailable;
        }

        let (scope, rule) = match request.scope {
            ApprovalScope::Permanent(rule) if !rule.is_empty() => {
                if let Some(store) = self.permanent.as_ref().map(Permanent::store) {
                    match store.contains(request.tool_name, rule).await {
                        Ok(true) => return ApprovalDecision::Approved,
                        Ok(false) => {}
                        Err(_) => return ApprovalDecision::StorageUnavailable,
                    }
                    (ApprovalScope::Permanent(rule), Some(rule))
                } else {
                    (ApprovalScope::Session(rule), Some(rule))
                }
            }
            ApprovalScope::Session(rule) if !rule.is_empty() => {
                (ApprovalScope::Session(rule), Some(rule))
            }
            _ => (ApprovalScope::Once, None),
        };
        if let Some(rule) = rule
            && self
                .grants
                .lock()
                .await
                .get(request.tool_name)
                .is_some_and(|rules| rules.contains(rule))
        {
            return ApprovalDecision::Approved;
        }

        let Some(prompt) = prompt else {
            return ApprovalDecision::Unavailable;
        };
        let question = ApprovalRequest { scope, ..*request };
        let choice = if prompt.manages_timeout() {
            prompt.ask(session, &question).await
        } else {
            match tokio::time::timeout(self.timeout, prompt.ask(session, &question)).await {
                Ok(choice) => choice,
                Err(_) => PromptChoice::TimedOut,
            }
        };
        match choice {
            PromptChoice::Once => ApprovalDecision::Approved,
            PromptChoice::Session => {
                let Some(rule) = rule else {
                    return ApprovalDecision::Denied;
                };
                self.grants
                    .lock()
                    .await
                    .entry(request.tool_name.to_owned())
                    .or_default()
                    .insert(rule.to_owned());
                ApprovalDecision::Approved
            }
            PromptChoice::Always => {
                let (ApprovalScope::Permanent(rule), Some(store)) =
                    (scope, self.permanent.as_ref().map(Permanent::store))
                else {
                    return ApprovalDecision::Denied;
                };
                match store.grant(request.tool_name, rule).await {
                    Ok(()) => ApprovalDecision::Approved,
                    Err(_) => ApprovalDecision::StorageUnavailable,
                }
            }
            PromptChoice::Deny => ApprovalDecision::Denied,
            PromptChoice::TimedOut => ApprovalDecision::TimedOut,
            PromptChoice::Unavailable => ApprovalDecision::Unavailable,
        }
    }
}
