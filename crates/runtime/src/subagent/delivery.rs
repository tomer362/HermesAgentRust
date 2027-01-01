//! Durable background-delegation completion delivery: claim, acknowledge, release,
//! defer, drop and restart replay.
//!
//! Mirrors the bounded delivery half of upstream `agent/subagents/background.py` and
//! `persistence/authority/coordination.py`: terminal completion events are persisted before
//! publication, a consumer must hold a live claim to deliver them, attempts are bounded and
//! a failed claim can be released or deferred. Early per-task failure notices are interim
//! events and never enter this ledger.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DELEGATION_MAX_DELIVERY_ATTEMPTS: u32 = 8;
pub const DELEGATION_CLAIM_STALE_SECONDS: f64 = 300.0;
pub const DELEGATION_REPLAY_MAX_AGE_SECONDS: f64 = 48.0 * 3600.0;
pub const DELEGATION_ORPHAN_STALE_SECONDS: f64 = 60.0;

pub const DELIVERY_PENDING: &str = "pending";
pub const DELIVERY_DELIVERED: &str = "delivered";
pub const DELIVERY_DROPPED: &str = "dropped";

/// Result of handing one completion event to a [`crate::subagent::CompletionDelivery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The consumer accepted the event; acknowledge the durable claim.
    Accepted,
    /// The consumer failed to route it; release the claim (spending the attempt).
    Retry,
    /// The consumer was not ready (busy/offline); return to pending without spending an attempt.
    Deferred,
    /// The target is permanently gone; converge to terminal `dropped`.
    Dropped,
}

/// Durable row for one terminal background-delegation completion event.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SubagentCompletionRecord {
    pub delegation_id: String,
    pub event: Value,
    #[serde(default = "default_delivery_state")]
    pub delivery_state: String,
    #[serde(default)]
    pub delivery_attempts: u32,
    #[serde(default)]
    pub claim_id: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<f64>,
    #[serde(default)]
    pub delivered_at: Option<f64>,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
}

fn default_delivery_state() -> String {
    DELIVERY_PENDING.to_owned()
}

impl SubagentCompletionRecord {
    pub fn pending(delegation_id: impl Into<String>, event: Value, now: f64) -> Self {
        Self {
            delegation_id: delegation_id.into(),
            event,
            delivery_state: DELIVERY_PENDING.to_owned(),
            delivery_attempts: 0,
            claim_id: None,
            claimed_at: None,
            delivered_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.delivery_state == DELIVERY_PENDING
    }

    pub fn claim_is_live(&self, now: f64) -> bool {
        self.claim_id.is_some()
            && self
                .claimed_at
                .is_some_and(|claimed_at| now - claimed_at < DELEGATION_CLAIM_STALE_SECONDS)
    }

    pub fn claim(&mut self, claim_id: &str, now: f64) -> bool {
        if self.delivery_state != DELIVERY_PENDING {
            return false;
        }
        if self.claim_is_live(now) {
            return false;
        }
        if self.delivery_attempts >= DELEGATION_MAX_DELIVERY_ATTEMPTS {
            self.delivery_state = DELIVERY_DROPPED.to_owned();
            self.claim_id = None;
            self.claimed_at = None;
            self.updated_at = now;
            return false;
        }
        self.claim_id = Some(claim_id.to_owned());
        self.claimed_at = Some(now);
        self.delivery_attempts = self.delivery_attempts.saturating_add(1);
        self.updated_at = now;
        true
    }

    pub fn acknowledge(&mut self, claim_id: &str, now: f64) -> bool {
        if self.delivery_state != DELIVERY_PENDING || self.claim_id.as_deref() != Some(claim_id) {
            return false;
        }
        self.delivery_state = DELIVERY_DELIVERED.to_owned();
        self.claim_id = None;
        self.claimed_at = None;
        self.delivered_at = Some(now);
        self.updated_at = now;
        true
    }

    pub fn release(&mut self, claim_id: &str, now: f64) -> bool {
        if self.delivery_state != DELIVERY_PENDING || self.claim_id.as_deref() != Some(claim_id) {
            return false;
        }
        self.claim_id = None;
        self.claimed_at = None;
        if self.delivery_attempts >= DELEGATION_MAX_DELIVERY_ATTEMPTS {
            self.delivery_state = DELIVERY_DROPPED.to_owned();
        }
        self.updated_at = now;
        true
    }

    pub fn defer(&mut self, claim_id: &str, now: f64) -> bool {
        if self.delivery_state != DELIVERY_PENDING || self.claim_id.as_deref() != Some(claim_id) {
            return false;
        }
        self.claim_id = None;
        self.claimed_at = None;
        self.delivery_attempts = self.delivery_attempts.saturating_sub(1);
        self.updated_at = now;
        true
    }

    pub fn drop_claim(&mut self, claim_id: &str, now: f64) -> bool {
        if self.delivery_state != DELIVERY_PENDING || self.claim_id.as_deref() != Some(claim_id) {
            return false;
        }
        self.delivery_state = DELIVERY_DROPPED.to_owned();
        self.claim_id = None;
        self.claimed_at = None;
        self.updated_at = now;
        true
    }

    /// Return an acknowledged completion to pending for a re-offer, bounded by the delivery
    /// attempt budget.
    pub fn reopen(&mut self, now: f64) -> Option<Self> {
        if self.delivery_state != DELIVERY_DELIVERED {
            return None;
        }
        if self.delivery_attempts >= DELEGATION_MAX_DELIVERY_ATTEMPTS {
            self.delivery_state = DELIVERY_DROPPED.to_owned();
            self.updated_at = now;
            return None;
        }
        self.delivery_state = DELIVERY_PENDING.to_owned();
        self.delivered_at = None;
        self.claim_id = None;
        self.claimed_at = None;
        self.updated_at = now;
        Some(self.clone())
    }
}

/// Whether an async delegation event is an early per-task notice for a batch that is still
/// running. Interim notices share the batch's `delegation_id` but are not durable completions.
pub fn is_interim_delegation_event(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("async_delegation")
        && event.get("task_failure_notice").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claims_respect_lease_attempt_budget_and_ack() {
        let event = json!({"type": "async_delegation", "delegation_id": "deleg_1"});
        let mut record = SubagentCompletionRecord::pending("deleg_1", event, 10.0);
        assert!(record.claim("claim-a", 10.5));
        assert_eq!(record.delivery_attempts, 1);
        assert!(!record.claim("claim-b", 11.0));
        assert!(!record.acknowledge("claim-b", 11.0));
        assert!(record.acknowledge("claim-a", 12.0));
        assert_eq!(record.delivery_state, DELIVERY_DELIVERED);
        assert!(record.reopen(13.0).is_some());
        assert_eq!(record.delivery_state, DELIVERY_PENDING);

        // A stale claim can be taken over and each claim spends one attempt.
        assert!(record.claim("claim-c", 14.0));
        assert_eq!(record.delivery_attempts, 2);
        assert!(!record.claim("claim-d", 100.0));
        assert!(record.claim("claim-d", 14.0 + DELEGATION_CLAIM_STALE_SECONDS + 1.0));
        assert_eq!(record.delivery_attempts, 3);
        assert!(!record.release("claim-c", 315.0));
        assert!(record.defer("claim-d", 316.0));
        assert_eq!(record.delivery_attempts, 2);
        let mut now = 2_000.0;
        loop {
            let claim_id = format!("claim-{now}");
            if !record.claim(&claim_id, now) {
                break;
            }
            if record.delivery_attempts >= DELEGATION_MAX_DELIVERY_ATTEMPTS {
                assert!(record.acknowledge(&claim_id, now + 1.0));
                if record.reopen(now + 2.0).is_none() {
                    break;
                }
            } else {
                assert!(record.acknowledge(&claim_id, now + 1.0));
                assert!(record.reopen(now + 2.0).is_some());
            }
            now += 1_000.0;
        }
        assert_eq!(record.delivery_state, DELIVERY_DROPPED);
        assert_eq!(record.delivery_attempts, DELEGATION_MAX_DELIVERY_ATTEMPTS);
    }

    #[test]
    fn interim_notice_detection_only_matches_batch_notice() {
        assert!(is_interim_delegation_event(&json!({
            "type": "async_delegation", "task_failure_notice": true
        })));
        assert!(!is_interim_delegation_event(&json!({
            "type": "async_delegation", "status": "completed"
        })));
    }
}
