//! Telegram polling health state machine, modelled on upstream
//! `plugins/platforms/telegram/adapter.py` (`_polling_heartbeat_loop`, `_check_polling_stall`,
//! `_probe_pending_updates`, conflict quiet banking).
//!
//! The state machine is pure and takes caller-supplied monotonic milliseconds so tests can drive
//! it with a fake clock. `TelegramPlatform::listen` runs the heartbeat and restarts a wedged or
//! stopped `getUpdates` loop when it trips.

use std::time::Duration;

pub const DEFAULT_HEARTBEAT_MS: u64 = 90_000;
pub const DEFAULT_CONFIRM_INTERVAL_MS: u64 = 30_000;
pub const DEFAULT_STALL_TIMEOUT_MS: u64 = 150_000;
pub const DEFAULT_CONFLICT_QUIET_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollingWatchdogConfig {
    pub heartbeat_ms: u64,
    pub confirm_ms: u64,
    pub stall_timeout_ms: u64,
    pub conflict_quiet_ms: u64,
    pub pending_confirmations: u32,
}

impl Default for PollingWatchdogConfig {
    fn default() -> Self {
        Self {
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            confirm_ms: DEFAULT_CONFIRM_INTERVAL_MS,
            stall_timeout_ms: DEFAULT_STALL_TIMEOUT_MS,
            conflict_quiet_ms: DEFAULT_CONFLICT_QUIET_MS,
            pending_confirmations: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogAction {
    Healthy,
    /// A first stuck-queue observation: re-probe after the short confirm interval.
    ConfirmPromptly,
    /// Two consecutive probes found queued updates not draining (or a stalled getUpdates):
    /// restart the polling loop.
    Restart,
}

#[derive(Debug, Clone)]
pub struct PollingWatchdog {
    config: PollingWatchdogConfig,
    generation: u64,
    generation_started_ms: u64,
    last_progress_ms: Option<u64>,
    pending_stuck_count: u32,
    conflict_count: u32,
    conflict_banked_ms: u64,
    conflict_quiet_since_ms: Option<u64>,
}

impl PollingWatchdog {
    pub fn new(config: PollingWatchdogConfig) -> Self {
        Self {
            config,
            generation: 0,
            generation_started_ms: 0,
            last_progress_ms: None,
            pending_stuck_count: 0,
            conflict_count: 0,
            conflict_banked_ms: 0,
            conflict_quiet_since_ms: None,
        }
    }

    pub fn heartbeat_delay(&self) -> Duration {
        Duration::from_millis(self.config.heartbeat_ms.max(1))
    }

    #[cfg(test)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub fn pending_stuck_count(&self) -> u32 {
        self.pending_stuck_count
    }

    #[cfg(test)]
    pub fn conflict_count(&self) -> u32 {
        self.conflict_count
    }

    /// Start a new polling generation; a generation that never completes a round-trip is measured
    /// from its start time (upstream verifier fallback).
    pub fn begin_generation(&mut self, now_ms: u64) {
        self.generation += 1;
        self.generation_started_ms = now_ms;
        self.last_progress_ms = None;
        self.pending_stuck_count = 0;
    }

    /// Record one completed `getUpdates` round-trip (even an empty array is progress).
    pub fn record_progress(&mut self, now_ms: u64) {
        self.last_progress_ms = Some(now_ms);
        self.pending_stuck_count = 0;
        self.note_conflict_quiet_progress(now_ms);
    }

    /// Seconds (milliseconds) since the last round-trip, or generation age when none completed.
    pub fn stalled_for_ms(&self, now_ms: u64) -> Option<u64> {
        let since = self.last_progress_ms.unwrap_or(self.generation_started_ms);
        Some(now_ms.saturating_sub(since))
    }

    /// True when no `getUpdates` round-trip completed within the stall timeout.
    pub fn is_stalled(&self, now_ms: u64) -> bool {
        self.generation > 0
            && self
                .stalled_for_ms(now_ms)
                .is_some_and(|stalled| stalled > self.config.stall_timeout_ms)
    }

    /// Observe a `getWebhookInfo.pending_update_count` probe. Two consecutive probes with queued
    /// updates escalate to a restart; a drained queue ends the re-check.
    pub fn observe_pending(&mut self, pending: u64, now_ms: u64) -> WatchdogAction {
        if self.is_stalled(now_ms) {
            self.pending_stuck_count = 0;
            return WatchdogAction::Restart;
        }
        if pending == 0 {
            self.pending_stuck_count = 0;
            return WatchdogAction::Healthy;
        }
        self.pending_stuck_count = self.pending_stuck_count.saturating_add(1);
        if self.pending_stuck_count >= self.config.pending_confirmations.max(1) {
            self.pending_stuck_count = 0;
            return WatchdogAction::Restart;
        }
        WatchdogAction::ConfirmPromptly
    }

    /// Note a 409 polling conflict (another poller). The quiet window banks healthy time from
    /// the previous generation so recovery downtime does not extend a conflict episode.
    pub fn note_conflict(&mut self) {
        self.conflict_count = self.conflict_count.saturating_add(1);
        self.conflict_quiet_since_ms = None;
    }

    fn note_conflict_quiet_progress(&mut self, now_ms: u64) {
        if self.conflict_count == 0 {
            return;
        }
        match self.conflict_quiet_since_ms {
            None => self.conflict_quiet_since_ms = Some(now_ms),
            Some(since) => {
                if self
                    .conflict_banked_ms
                    .saturating_add(now_ms.saturating_sub(since))
                    >= self.config.conflict_quiet_ms
                {
                    self.conflict_count = 0;
                    self.conflict_banked_ms = 0;
                    self.conflict_quiet_since_ms = None;
                }
            }
        }
    }

    /// A new polling generation pauses the conflict quiet window; healthy time proven so far is
    /// retained until a 409 empties it.
    pub fn pause_conflict_quiet_window(&mut self) {
        if let (Some(since), Some(last)) = (self.conflict_quiet_since_ms, self.last_progress_ms) {
            self.conflict_banked_ms = self
                .conflict_banked_ms
                .saturating_add(last.saturating_sub(since));
        }
        self.conflict_quiet_since_ms = None;
    }

    /// Reset the conflict episode (a 409 empties the bank).
    #[cfg(test)]
    pub fn reset_conflict(&mut self) {
        self.conflict_count = 0;
        self.conflict_banked_ms = 0;
        self.conflict_quiet_since_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watchdog() -> PollingWatchdog {
        PollingWatchdog::new(PollingWatchdogConfig {
            heartbeat_ms: 1_000,
            confirm_ms: 250,
            stall_timeout_ms: 150_000,
            conflict_quiet_ms: 120_000,
            pending_confirmations: 2,
        })
    }

    #[test]
    fn fresh_progress_never_stalls_and_stale_progress_restarts() {
        let mut state = watchdog();
        state.begin_generation(1_000);
        assert!(!state.is_stalled(151_000));
        assert!(state.is_stalled(151_001));
        state.record_progress(10_000);
        assert!(!state.is_stalled(160_000));
        assert!(state.is_stalled(160_001));
        assert_eq!(state.observe_pending(0, 160_002), WatchdogAction::Restart);
        assert_eq!(state.generation(), 1);
    }

    #[test]
    fn pending_probe_requires_two_consecutive_stuck_observations() {
        let mut state = watchdog();
        state.begin_generation(0);
        state.record_progress(0);
        assert_eq!(
            state.observe_pending(9, 100),
            WatchdogAction::ConfirmPromptly
        );
        assert_eq!(state.pending_stuck_count(), 1);
        // A drained queue clears the re-check instead of escalating a transient.
        assert_eq!(state.observe_pending(0, 200), WatchdogAction::Healthy);
        assert_eq!(state.pending_stuck_count(), 0);
        assert_eq!(
            state.observe_pending(9, 300),
            WatchdogAction::ConfirmPromptly
        );
        assert_eq!(state.observe_pending(4, 400), WatchdogAction::Restart);
        assert_eq!(state.pending_stuck_count(), 0);
    }

    #[test]
    fn progress_clears_pending_confirmation() {
        let mut state = watchdog();
        state.begin_generation(0);
        state.record_progress(0);
        assert_eq!(
            state.observe_pending(3, 50),
            WatchdogAction::ConfirmPromptly
        );
        state.record_progress(75);
        assert_eq!(state.pending_stuck_count(), 0);
        assert!(!state.is_stalled(150_000));
    }

    #[test]
    fn generation_without_progress_ages_from_start() {
        let mut state = watchdog();
        state.begin_generation(5_000);
        assert!(!state.is_stalled(155_000));
        assert!(state.is_stalled(155_001));
    }

    #[test]
    fn conflict_episode_ends_after_quiet_progress_window() {
        let mut state = watchdog();
        state.begin_generation(0);
        state.record_progress(0);
        state.note_conflict();
        assert_eq!(state.conflict_count(), 1);
        // Progress must be sustained for the quiet period.
        state.record_progress(10_000);
        assert_eq!(state.conflict_count(), 1);
        state.record_progress(70_000);
        assert_eq!(state.conflict_count(), 1);
        state.record_progress(130_000);
        assert_eq!(state.conflict_count(), 0);
        state.note_conflict();
        state.pause_conflict_quiet_window();
        // Reopening the window requires another full quiet period from the next progress.
        state.record_progress(140_000);
        state.record_progress(200_000);
        assert_eq!(state.conflict_count(), 1);
        state.record_progress(260_000);
        assert_eq!(state.conflict_count(), 0);
    }

    #[test]
    fn reset_conflict_empties_banked_progress() {
        let mut state = watchdog();
        state.begin_generation(0);
        state.record_progress(0);
        state.note_conflict();
        state.record_progress(50_000);
        state.pause_conflict_quiet_window();
        state.reset_conflict();
        assert_eq!(state.conflict_count(), 0);
        state.note_conflict();
        state.record_progress(60_000);
        state.record_progress(110_000);
        assert_eq!(state.conflict_count(), 1);
    }
}
