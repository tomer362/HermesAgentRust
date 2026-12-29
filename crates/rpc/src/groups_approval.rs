//! Process-local live approval waiters for hosted-room member turns.
//!
//! Bounded port of the room approval path in upstream `tui_gateway/hosted_room_service.py`
//! (`approve_room_task` / `_dispatch_approval`): a running member attempt registers the exact
//! `(room_id, member_id, task_id, execution_generation, request_id)` waiter; `groups.approve`
//! resolves only that exact attempt with `once` or `deny`, and Stop/Discard/Retry/Disband withdraw
//! any pending waiter so a late Allow fails closed as `room_approval_not_pending`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq)]
pub struct HostedRoomApproval {
    pub request_id: String,
    pub room_id: String,
    pub member_id: String,
    pub task_id: String,
    pub execution_generation: i64,
    pub command: String,
    pub description: String,
    pub choices: Vec<String>,
    pub created_at: Option<f64>,
}

impl HostedRoomApproval {
    pub fn to_value(&self) -> Value {
        let mut value = json!({
            "request_id": self.request_id,
            "room_id": self.room_id,
            "member_id": self.member_id,
            "task_id": self.task_id,
            "execution_generation": self.execution_generation,
            "command": self.command,
            "description": self.description,
            "choices": self.choices,
        });
        if let Some(created_at) = self.created_at {
            value["created_at"] = json!(created_at);
        }
        value
    }

    fn same_coordinates(&self, other: &HostedRoomApproval) -> bool {
        self.request_id == other.request_id
            && self.room_id == other.room_id
            && self.member_id == other.member_id
            && self.task_id == other.task_id
            && self.execution_generation == other.execution_generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalResolveError {
    InvalidChoice,
    NotPending,
}

struct Waiter {
    approval: HostedRoomApproval,
    resolution: Mutex<Option<String>>,
    notify: Notify,
}

impl Waiter {
    fn resolve(&self, choice: &str) -> bool {
        let mut resolution = self
            .resolution
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if resolution.is_some() {
            return false;
        }
        *resolution = Some(choice.to_owned());
        drop(resolution);
        self.notify.notify_waiters();
        self.notify.notify_one();
        true
    }

    fn resolved(&self) -> Option<String> {
        self.resolution
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
pub struct HostedRoomApprovalRegistry {
    waiters: Mutex<HashMap<String, std::sync::Arc<Waiter>>>,
}

static SHARED: LazyLock<HostedRoomApprovalRegistry> =
    LazyLock::new(HostedRoomApprovalRegistry::new);

/// Shared process-wide registry used by `groups.*` RPC handlers and the room service worker.
pub fn shared_registry() -> &'static HostedRoomApprovalRegistry {
    &SHARED
}

fn valid_identifier(value: &str) -> bool {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    !value.is_empty() && value.len() <= 256 && valid_start && valid_rest
}

impl HostedRoomApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one live waiter. Re-registering the exact same request is idempotent; a
    /// conflicting request id fails closed.
    pub fn register(&self, approval: HostedRoomApproval) -> Result<HostedRoomApproval, String> {
        let approval = normalize(approval)?;
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = waiters.get(&approval.request_id) {
            if existing.approval.same_coordinates(&approval) {
                return Ok(existing.approval.clone());
            }
            return Err("approval request_id already exists with different coordinates".to_owned());
        }
        let snapshot = approval.clone();
        waiters.insert(
            approval.request_id.clone(),
            std::sync::Arc::new(Waiter {
                approval,
                resolution: Mutex::new(None),
                notify: Notify::new(),
            }),
        );
        Ok(snapshot)
    }

    pub fn get(&self, request_id: &str) -> Option<HostedRoomApproval> {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request_id)
            .map(|waiter| waiter.approval.clone())
    }

    pub fn pending_for_room(&self, room_id: &str) -> Vec<HostedRoomApproval> {
        let mut pending: Vec<HostedRoomApproval> = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|waiter| waiter.approval.room_id == room_id)
            .map(|waiter| waiter.approval.clone())
            .collect();
        pending.sort_by(|left, right| {
            left.request_id
                .cmp(&right.request_id)
                .then(left.task_id.cmp(&right.task_id))
        });
        pending
    }

    pub fn pending_for_task(
        &self,
        room_id: &str,
        member_id: &str,
        task_id: &str,
        execution_generation: i64,
    ) -> Option<HostedRoomApproval> {
        let mut approvals: Vec<HostedRoomApproval> = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|waiter| {
                waiter.approval.room_id == room_id
                    && waiter.approval.member_id == member_id
                    && waiter.approval.task_id == task_id
                    && waiter.approval.execution_generation == execution_generation
            })
            .map(|waiter| waiter.approval.clone())
            .collect();
        approvals.sort_by(|left, right| {
            left.created_at
                .unwrap_or(0.0)
                .total_cmp(&right.created_at.unwrap_or(0.0))
                .then_with(|| left.request_id.cmp(&right.request_id))
        });
        approvals.into_iter().next()
    }

    /// Resolve the exact pending attempt. Any mismatch or unknown coordinate fails closed.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        &self,
        room_id: &str,
        member_id: &str,
        task_id: &str,
        execution_generation: i64,
        request_id: &str,
        choice: &str,
    ) -> Result<HostedRoomApproval, ApprovalResolveError> {
        if !matches!(choice, "once" | "deny") {
            return Err(ApprovalResolveError::InvalidChoice);
        }
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(waiter) = waiters.get(request_id).cloned() else {
            return Err(ApprovalResolveError::NotPending);
        };
        if waiter.approval.room_id != room_id
            || waiter.approval.member_id != member_id
            || waiter.approval.task_id != task_id
            || waiter.approval.execution_generation != execution_generation
            || !waiter
                .approval
                .choices
                .iter()
                .any(|allowed| allowed == choice)
        {
            return Err(ApprovalResolveError::NotPending);
        }
        waiters.remove(request_id);
        waiter.resolve(choice);
        Ok(waiter.approval.clone())
    }

    /// Withdraw all pending approvals for one exact attempt (Stop/Discard/Retry).
    pub fn withdraw_task(
        &self,
        room_id: &str,
        member_id: &str,
        task_id: &str,
        execution_generation: i64,
    ) -> Vec<HostedRoomApproval> {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let ids: Vec<String> = waiters
            .iter()
            .filter(|(_, waiter)| {
                waiter.approval.room_id == room_id
                    && waiter.approval.member_id == member_id
                    && waiter.approval.task_id == task_id
                    && waiter.approval.execution_generation == execution_generation
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut removed = Vec::new();
        for id in ids {
            if let Some(waiter) = waiters.remove(&id) {
                waiter.resolve("cancelled");
                removed.push(waiter.approval.clone());
            }
        }
        removed
    }

    /// Withdraw every pending approval for a room (Stop/Disband).
    pub fn withdraw_room(&self, room_id: &str) -> Vec<HostedRoomApproval> {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let ids: Vec<String> = waiters
            .iter()
            .filter(|(_, waiter)| waiter.approval.room_id == room_id)
            .map(|(id, _)| id.clone())
            .collect();
        let mut removed = Vec::new();
        for id in ids {
            if let Some(waiter) = waiters.remove(&id) {
                waiter.resolve("cancelled");
                removed.push(waiter.approval.clone());
            }
        }
        removed
    }

    /// Wait for a live waiter to be answered or withdrawn; `None` when the request is unknown or
    /// its waiter was withdrawn/cancelled.
    pub async fn wait_for_resolution(
        &self,
        request_id: &str,
        timeout: Option<std::time::Duration>,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let waiter = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request_id)
            .cloned()?;
        let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);
        let resolved = loop {
            if let Some(choice) = waiter.resolved() {
                if choice == "cancelled" {
                    break None;
                }
                break Some(choice);
            }
            let notified = waiter.notify.notified();
            tokio::pin!(notified);
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => {
                        self.withdraw_room_task(request_id);
                        break None;
                    }
                    () = cancel.cancelled() => {
                        self.withdraw_room_task(request_id);
                        break None;
                    }
                }
            } else {
                tokio::select! {
                    () = &mut notified => {}
                    () = cancel.cancelled() => {
                        self.withdraw_room_task(request_id);
                        break None;
                    }
                }
            }
        };
        resolved
    }

    fn withdraw_room_task(&self, request_id: &str) {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waiter) = waiters.remove(request_id) {
            waiter.resolve("cancelled");
        }
    }
}

fn normalize(mut approval: HostedRoomApproval) -> Result<HostedRoomApproval, String> {
    for (value, label) in [
        (approval.request_id.as_str(), "request_id"),
        (approval.room_id.as_str(), "room_id"),
        (approval.member_id.as_str(), "member_id"),
        (approval.task_id.as_str(), "task_id"),
    ] {
        if !valid_identifier(value) {
            return Err(format!("invalid {label}"));
        }
    }
    approval.request_id = approval.request_id.trim().to_owned();
    approval.room_id = approval.room_id.trim().to_owned();
    approval.member_id = approval.member_id.trim().to_owned();
    approval.task_id = approval.task_id.trim().to_owned();
    if approval.execution_generation < 1 {
        return Err("execution_generation must be a positive integer".to_owned());
    }
    if approval.command.chars().count() > 64 * 1024
        || approval.description.chars().count() > 64 * 1024
    {
        return Err("approval command/description is too long".to_owned());
    }
    let choices: Vec<String> = if approval.choices.is_empty() {
        vec!["once".to_owned(), "deny".to_owned()]
    } else {
        let mut filtered = Vec::new();
        for choice in &approval.choices {
            if matches!(choice.as_str(), "once" | "deny") && !filtered.contains(choice) {
                filtered.push(choice.clone());
            }
        }
        if filtered.is_empty() {
            vec!["once".to_owned(), "deny".to_owned()]
        } else {
            filtered
        }
    };
    approval.choices = choices;
    Ok(approval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn approval(request_id: &str) -> HostedRoomApproval {
        HostedRoomApproval {
            request_id: request_id.to_owned(),
            room_id: "room".to_owned(),
            member_id: "ada".to_owned(),
            task_id: "dtask:1".to_owned(),
            execution_generation: 2,
            command: "rm -rf /tmp/x".to_owned(),
            description: "dangerous".to_owned(),
            choices: vec!["once".to_owned(), "deny".to_owned()],
            created_at: Some(10.0),
        }
    }

    #[tokio::test]
    async fn exact_approval_resolves_waiter_and_withdraws_on_stop() {
        let registry = std::sync::Arc::new(HostedRoomApprovalRegistry::new());
        registry.register(approval("req-1")).unwrap();
        registry.register(approval("req-2")).unwrap();
        assert_eq!(registry.pending_for_room("room").len(), 2);
        assert!(
            registry
                .pending_for_task("room", "ada", "dtask:1", 2)
                .is_some()
        );
        let waiter = {
            let registry = std::sync::Arc::clone(&registry);
            tokio::spawn(async move {
                registry
                    .wait_for_resolution(
                        "req-1",
                        Some(Duration::from_secs(5)),
                        &CancellationToken::new(),
                    )
                    .await
            })
        };
        tokio::task::yield_now().await;
        let registered = registry
            .pending_for_task("room", "ada", "dtask:1", 2)
            .unwrap();
        assert_eq!(registered.request_id, "req-1");
        // Wrong coordinates or choice fail closed and keep the waiter pending.
        assert_eq!(
            registry.resolve("room", "ada", "dtask:2", 2, "req-1", "once"),
            Err(ApprovalResolveError::NotPending)
        );
        assert_eq!(
            registry.resolve("room", "ada", "dtask:1", 2, "req-1", "always"),
            Err(ApprovalResolveError::InvalidChoice)
        );
        let resolved = registry
            .resolve("room", "ada", "dtask:1", 2, "req-1", "once")
            .unwrap();
        assert_eq!(resolved.request_id, "req-1");
        assert_eq!(waiter.await.unwrap().as_deref(), Some("once"));
        assert_eq!(registry.pending_for_room("room").len(), 1);
        let withdrawn = registry.withdraw_task("room", "ada", "dtask:1", 2);
        assert_eq!(withdrawn.len(), 1);
        assert!(registry.pending_for_room("room").is_empty());
    }

    #[tokio::test]
    async fn withdrawal_wakes_waiter_as_none() {
        let registry = std::sync::Arc::new(HostedRoomApprovalRegistry::new());
        registry.register(approval("req-1")).unwrap();
        let waiting = {
            let registry = std::sync::Arc::clone(&registry);
            tokio::spawn(async move {
                registry
                    .wait_for_resolution(
                        "req-1",
                        Some(Duration::from_secs(5)),
                        &CancellationToken::new(),
                    )
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(registry.withdraw_room("room").len(), 1);
        assert_eq!(waiting.await.unwrap(), None);
    }
}
