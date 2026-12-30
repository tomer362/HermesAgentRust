//! Pure client runtime timer seam.
//!
//! The terminal loop drives heartbeat and MCP interactive polling on wall-clock
//! intervals. Keeping the scheduling math in a pure state machine driven by an
//! explicit `now_ms` makes it deterministically testable without sleeping and
//! matches the `App::on_tick(now_ms)` testing seam used for subagent/stats
//! polling.

pub const DEFAULT_HEARTBEAT_MS: u64 = 15_000;
pub const DEFAULT_MCP_POLL_MS: u64 = 750;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeIntervals {
    pub heartbeat_ms: u64,
    pub mcp_poll_ms: u64,
}

impl Default for RuntimeIntervals {
    fn default() -> Self {
        Self {
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            mcp_poll_ms: DEFAULT_MCP_POLL_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeTick {
    pub heartbeat: bool,
    pub mcp_poll: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientRuntime {
    intervals: RuntimeIntervals,
    last_heartbeat_ms: u64,
    last_mcp_poll_ms: u64,
}

impl ClientRuntime {
    /// Start timers at `now_ms`. The first MCP poll is due immediately (the
    /// session may already have pending host requests), while the first
    /// heartbeat waits one full interval.
    pub fn new(now_ms: u64) -> Self {
        Self::with_intervals(now_ms, RuntimeIntervals::default())
    }

    pub fn with_intervals(now_ms: u64, intervals: RuntimeIntervals) -> Self {
        Self {
            intervals,
            last_heartbeat_ms: now_ms,
            last_mcp_poll_ms: now_ms.saturating_sub(intervals.mcp_poll_ms),
        }
    }

    pub fn on_tick(&mut self, now_ms: u64) -> RuntimeTick {
        let mut tick = RuntimeTick::default();
        if now_ms.saturating_sub(self.last_heartbeat_ms) >= self.intervals.heartbeat_ms {
            self.last_heartbeat_ms = now_ms;
            tick.heartbeat = true;
        }
        if now_ms.saturating_sub(self.last_mcp_poll_ms) >= self.intervals.mcp_poll_ms {
            self.last_mcp_poll_ms = now_ms;
            tick.mcp_poll = true;
        }
        tick
    }

    pub fn intervals(&self) -> RuntimeIntervals {
        self.intervals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_polls_immediately_then_on_interval_and_heartbeat_every_15s() {
        let mut runtime = ClientRuntime::new(10_000);
        assert_eq!(
            runtime.on_tick(10_000),
            RuntimeTick {
                heartbeat: false,
                mcp_poll: true
            }
        );
        assert_eq!(runtime.on_tick(10_100), RuntimeTick::default());
        assert_eq!(
            runtime.on_tick(10_750),
            RuntimeTick {
                heartbeat: false,
                mcp_poll: true
            }
        );
        assert_eq!(
            runtime.on_tick(25_000),
            RuntimeTick {
                heartbeat: true,
                mcp_poll: true
            }
        );
        assert_eq!(runtime.on_tick(25_100), RuntimeTick::default());
    }

    #[test]
    fn custom_intervals_and_backwards_clock_are_saturating() {
        let mut runtime = ClientRuntime::with_intervals(
            1_000,
            RuntimeIntervals {
                heartbeat_ms: 500,
                mcp_poll_ms: 100,
            },
        );
        assert!(runtime.on_tick(1_000).mcp_poll);
        assert!(runtime.on_tick(1_500).heartbeat);
        assert!(!runtime.on_tick(10).heartbeat);
    }
}
