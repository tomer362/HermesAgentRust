//! Progress-based stale-runner detection (`agent/subagents/background.py`).
//!
//! No wall-clock timeout: a slow child is never killed for taking long. The registry samples an
//! injectable progress token; a frozen token past the idle or in-tool threshold marks the child
//! `stalling`, cancels it, and force-finalizes a terminal `stalled` entry once the grace window
//! passes without the runner unwinding.

use serde_json::{Value, json};

pub const STALE_IDLE_SECONDS: f64 = 450.0;
pub const STALE_IN_TOOL_SECONDS: f64 = 1200.0;
pub const STALL_GRACE_SECONDS: f64 = 120.0;

/// Thresholds for stale detection; tests can shorten them or advance a fake clock.
#[derive(Clone, Debug, PartialEq)]
pub struct StallConfig {
    pub idle_seconds: f64,
    pub in_tool_seconds: f64,
    pub grace_seconds: f64,
}

impl Default for StallConfig {
    fn default() -> Self {
        Self {
            idle_seconds: STALE_IDLE_SECONDS,
            in_tool_seconds: STALE_IN_TOOL_SECONDS,
            grace_seconds: STALL_GRACE_SECONDS,
        }
    }
}

impl StallConfig {
    pub fn limit_for(&self, in_tool: bool) -> f64 {
        if in_tool {
            self.in_tool_seconds
        } else {
            self.idle_seconds
        }
    }
}

/// Stall context captured when a child is marked stalling. Serialized as structured metadata on
/// the terminal entry/event so parent/UIs can distinguish a stall from a user stop.
#[derive(Clone, Debug, PartialEq)]
pub struct StallContext {
    pub quiet_seconds: f64,
    pub threshold_seconds: f64,
    pub in_tool: bool,
    pub grace_seconds: f64,
}

impl StallContext {
    pub fn meta(&self) -> Value {
        json!({
            "stalled_after_quiet_seconds": round2(self.quiet_seconds),
            "stall_threshold_seconds": self.threshold_seconds,
            "stall_phase": if self.in_tool { "in_tool" } else { "idle" },
            "stall_grace_seconds": self.grace_seconds,
        })
    }

    pub fn error_text(goal: &str) -> String {
        let goal = goal.split_whitespace().collect::<Vec<_>>().join(" ");
        let label = if goal.is_empty() {
            "The background task".to_owned()
        } else {
            let short: String = goal.chars().take(120).collect();
            format!("Background task \"{short}\"")
        };
        format!(
            "{label} stopped responding and was cancelled. Nothing else was affected; ask me to run it again if you still need it."
        )
    }
}

fn round2(seconds: f64) -> f64 {
    (seconds * 100.0).round() / 100.0
}

/// One sweep over live children; ids that newly began stalling and ids force-finalized this pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StallSweepReport {
    pub newly_stalling: Vec<String>,
    pub force_finalized: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_meta_and_error_name_task_and_phase() {
        let context = StallContext {
            quiet_seconds: 451.234,
            threshold_seconds: STALE_IDLE_SECONDS,
            in_tool: false,
            grace_seconds: STALL_GRACE_SECONDS,
        };
        let meta = context.meta();
        assert_eq!(meta["stalled_after_quiet_seconds"], json!(451.23));
        assert_eq!(meta["stall_phase"], json!("idle"));
        assert_eq!(meta["stall_grace_seconds"], json!(STALL_GRACE_SECONDS));
        let error = StallContext::error_text("inspect \"parser\"");
        assert!(error.contains("inspect \"parser\""));
        assert!(error.contains("stopped responding"));
        assert!(StallContext::error_text("").starts_with("The background task"));
        assert_eq!(
            StallConfig::default().limit_for(true),
            STALE_IN_TOOL_SECONDS
        );
    }
}
