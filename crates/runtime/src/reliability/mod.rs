//! Shared response-reliability ladders and context-safety reporting.
//!
//! This module hosts the bounded pieces of upstream's turn guards that are independent of a
//! specific wire adapter:
//!
//! - [`repetition`]: conservative detection of degenerate repetition loops (shared by the
//!   provider adapters' truncation/stream recovery and by the runtime turn loop).
//! - [`truncation`]: output-cap continuation/retry state and boosted output-cap arithmetic.
//! - [`empty`]: deterministic-empty detection, cost-aware retry budgets and the empty-response
//!   recovery ladder.
//! - [`context`]: context-window category breakdown and budget reporting.
//! - [`prompts`]: shared user/model-facing notices and nudges.

pub mod context;
pub mod empty;
pub mod prompts;
pub mod repetition;
pub mod truncation;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub use context::{ContextBreakdown, ContextBudget, ContextCategory, ContextInputs, ContextSource};
pub use empty::{
    EmptyAction, EmptyAttempt, EmptyGuard, EmptyObservation, EmptyResponseLadder,
    EmptyResponsePolicy,
};
pub use truncation::{TruncatedReply, TruncationAction, TruncationLadder, TruncationPolicy};

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Injectable clock/waiter used by response ladders.
///
/// Production uses [`SystemClock`]. Tests and deterministic hosts can supply [`ManualClock`] so
/// retry backoff is observable without wall-clock sleeps or scheduler flakiness.
pub trait RetryClock: Send + Sync {
    fn now(&self) -> f64;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Wall-clock implementation backed by `tokio::time::sleep`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl RetryClock for SystemClock {
    fn now(&self) -> f64 {
        unix_now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Deterministic manual clock: `sleep` records the requested duration and completes immediately.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: Mutex<f64>,
    sleeps: Mutex<Vec<Duration>>,
}

impl ManualClock {
    pub fn new(now: f64) -> Self {
        Self {
            now: Mutex::new(now),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    pub fn advance(&self, seconds: f64) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *now += seconds;
    }

    pub fn sleeps(&self) -> Vec<Duration> {
        self.sleeps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn total_slept(&self) -> Duration {
        self.sleeps().into_iter().sum()
    }
}

impl RetryClock for ManualClock {
    fn now(&self) -> f64 {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.sleeps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(duration);
        Box::pin(std::future::ready(()))
    }
}

/// Per-turn response-reliability configuration.
///
/// `ReliabilityPolicy::default()` matches upstream's defaults and enables the runtime empty
/// ladder. `ReliabilityPolicy::legacy()` preserves the pre-ladder turn behavior used by the
/// existing `run_turn` entry points (provider-owned ladders remain unchanged).
/// Storage-boundary redactor for persisted assistant reasoning mirrors.
pub type ReasoningRedactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Clone)]
pub struct ReliabilityPolicy {
    pub empty: EmptyResponsePolicy,
    pub truncation: TruncationPolicy,
    pub repetition_guard: bool,
    pub clock: Arc<dyn RetryClock>,
    /// Storage-boundary redactor for persisted assistant reasoning mirrors. `None` leaves the
    /// carrier verbatim; hosts pass a `security.redact_secrets`-gated redactor so unsigned
    /// reasoning text is masked while signed/opaque replay blobs stay byte-exact.
    pub reasoning_redactor: Option<ReasoningRedactor>,
}

impl fmt::Debug for ReliabilityPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReliabilityPolicy")
            .field("empty", &self.empty)
            .field("truncation", &self.truncation)
            .field("repetition_guard", &self.repetition_guard)
            .finish_non_exhaustive()
    }
}

impl ReliabilityPolicy {
    /// Upstream defaults with the runtime empty-response ladder enabled.
    pub fn upstream() -> Self {
        Self {
            empty: EmptyResponsePolicy::upstream(),
            truncation: TruncationPolicy::default(),
            repetition_guard: true,
            clock: Arc::new(SystemClock),
            reasoning_redactor: None,
        }
    }

    /// Preserve the existing runtime turn behavior: provider-owned ladders stay authoritative,
    /// no runtime empty retries are scheduled, and repetition/truncation guards still apply to
    /// explicit runtime signals.
    pub fn legacy() -> Self {
        Self {
            empty: EmptyResponsePolicy::legacy(),
            truncation: TruncationPolicy::default(),
            repetition_guard: true,
            clock: Arc::new(SystemClock),
            reasoning_redactor: None,
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn RetryClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Attach the profile's reasoning storage redactor (see [`reliability::redact_reasoning`]).
    pub fn with_reasoning_redactor(mut self, redactor: ReasoningRedactor) -> Self {
        self.reasoning_redactor = Some(redactor);
        self
    }

    /// Apply the configured storage-boundary redaction to one assistant reasoning carrier.
    pub fn redact_reasoning(&self, items: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        match self.reasoning_redactor.as_ref() {
            Some(redact) => {
                let redact = |text: &str| redact(text);
                hermes_contracts::reasoning::redact_reasoning_items(&items, &redact)
            }
            None => items,
        }
    }
}

impl Default for ReliabilityPolicy {
    fn default() -> Self {
        Self::upstream()
    }
}
