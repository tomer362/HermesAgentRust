//! Signal attachment rate-limit scheduler, ported from upstream
//! `plugins/platforms/signal/signal_rate_limit.py`.
//!
//! The bucket models Signal-Server's per-account attachment token bucket (capacity 50, default
//! refill 1 token / 4 s). All time is passed explicitly (`now` seconds) so tests use a fake clock
//! and never sleep.

use serde_json::{Value, json};

pub const MAX_ATTACHMENTS_PER_MSG: usize = 32;
pub const BUCKET_CAPACITY: f64 = 50.0;
pub const DEFAULT_RETRY_AFTER_SECONDS: f64 = 4.0;
pub const MAX_ATTEMPTS: usize = 2;
pub const PACING_NOTICE_THRESHOLD_SECONDS: f64 = 10.0;

#[derive(Debug, Clone)]
pub struct AttachmentScheduler {
    pub capacity: f64,
    pub tokens: f64,
    pub refill_rate: f64,
    pub last_refill: f64,
}

impl Default for AttachmentScheduler {
    fn default() -> Self {
        Self::new(BUCKET_CAPACITY, DEFAULT_RETRY_AFTER_SECONDS)
    }
}

impl AttachmentScheduler {
    pub fn new(capacity: f64, default_retry_after: f64) -> Self {
        let capacity = capacity.max(1.0);
        let retry = default_retry_after.max(0.001);
        Self {
            capacity,
            tokens: capacity,
            refill_rate: 1.0 / retry,
            last_refill: 0.0,
        }
    }

    /// Tokens the bucket would hold at `now` without mutating state.
    pub fn projected_tokens(&self, now: f64) -> f64 {
        let elapsed = (now - self.last_refill).max(0.0);
        if elapsed > 0.0 && self.tokens < self.capacity {
            (self.tokens + elapsed * self.refill_rate).min(self.capacity)
        } else {
            self.tokens
        }
    }

    /// Seconds until `n` tokens would be available (lock-free estimate).
    pub fn estimate_wait(&self, n: usize, now: f64) -> f64 {
        if n == 0 {
            return 0.0;
        }
        let deficit = n as f64 - self.projected_tokens(now);
        if deficit <= 0.0 {
            0.0
        } else {
            deficit / self.refill_rate
        }
    }

    /// Minimum wait before a send of `n` attachments should start. Refills the bucket up to
    /// `now` (without deducting tokens; call [`Self::report_rpc_duration`] after success).
    pub fn acquire_delay(&mut self, n: usize, now: f64) -> Result<f64, String> {
        if n == 0 {
            return Ok(0.0);
        }
        if n as f64 > self.capacity {
            return Err(format!(
                "Signal scheduler was called requesting {n} tokens (max is {})",
                self.capacity as usize
            ));
        }
        let wait = self.estimate_wait(n, now);
        self.tokens = self.projected_tokens(now);
        self.last_refill = now;
        Ok(wait)
    }

    /// Deduct tokens after a validated successful send RPC. No upload-window refill is credited.
    pub fn report_rpc_duration(&mut self, n_attachments: usize, now: f64) {
        if n_attachments == 0 {
            return;
        }
        let projected = self.projected_tokens(now);
        self.tokens = (projected - n_attachments as f64).max(0.0);
        self.last_refill = now;
    }

    /// Apply server 429 feedback: empty the bucket and recalibrate refill from `retry_after`.
    pub fn feedback(&mut self, retry_after: Option<f64>, now: f64) {
        if let Some(seconds) = retry_after.filter(|value| *value > 0.0) {
            self.refill_rate = 1.0 / seconds;
        }
        self.tokens = 0.0;
        self.last_refill = now;
    }

    pub fn state(&self, now: f64) -> Value {
        json!({
            "tokens": (self.projected_tokens(now) * 10.0).round() / 10.0,
            "capacity": self.capacity as usize,
            "refill_rate": (self.refill_rate * 10_000.0).round() / 10_000.0,
            "refill_seconds_per_token": if self.refill_rate > 0.0 {
                ((1.0 / self.refill_rate) * 10.0).round() / 10.0
            } else {
                f64::INFINITY
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_full_and_deducts_without_refill_credit() {
        let mut scheduler = AttachmentScheduler::default();
        let now = 100.0;
        assert_eq!(scheduler.estimate_wait(10, now), 0.0);
        scheduler.report_rpc_duration(10, now);
        assert_eq!(scheduler.tokens, 40.0);
        // One token refills every four seconds; no credit for the upload window.
        assert_eq!(scheduler.projected_tokens(103.0), 40.75);
        assert!((scheduler.estimate_wait(41, 103.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn acquire_waits_and_maxes_at_capacity() {
        let mut scheduler = AttachmentScheduler::new(10.0, 2.0);
        scheduler.report_rpc_duration(10, 0.0);
        // Empty bucket at 2s/token: 4 attachments need 8s.
        assert_eq!(scheduler.acquire_delay(4, 0.0).unwrap(), 8.0);
        // After the wait the projection is full; the helper does not deduct.
        assert_eq!(scheduler.acquire_delay(4, 8.0).unwrap(), 0.0);
        assert!(scheduler.acquire_delay(11, 8.0).is_err());
        assert_eq!(scheduler.acquire_delay(0, 8.0).unwrap(), 0.0);
    }

    #[test]
    fn feedback_empties_bucket_and_recalibrates_refill() {
        let mut scheduler = AttachmentScheduler::default();
        scheduler.report_rpc_duration(50, 0.0);
        scheduler.feedback(Some(2.0), 10.0);
        assert_eq!(scheduler.tokens, 0.0);
        assert_eq!(scheduler.refill_rate, 0.5);
        assert_eq!(scheduler.projected_tokens(14.0), 2.0);
        assert_eq!(scheduler.estimate_wait(5, 14.0), 6.0);
        let state = scheduler.state(14.0);
        assert_eq!(state["tokens"], json!(2.0));
        assert_eq!(state["capacity"], json!(50));
        // Feedback without a hint keeps the previous refill rate.
        scheduler.feedback(None, 20.0);
        assert_eq!(scheduler.refill_rate, 0.5);
        assert_eq!(scheduler.tokens, 0.0);
    }
}
