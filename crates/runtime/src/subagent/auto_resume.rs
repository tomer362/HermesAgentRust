//! Bounded automatic-resume policy for persisted resumable background children
//! (`agent/subagents/auto_resume.py`).
//!
//! The runtime keeps only the policy and eligibility arithmetic; the registry executes one
//! deterministic tick from persisted journal records with its injectable clock/runner.

pub const MAX_AUTO_ATTEMPTS: u32 = 2;
pub const DEFAULT_DEADLINE_MINUTES: f64 = 360.0;

/// Upstream `resume_message`: tells the child how it stopped and to check for side effects.
pub const AUTO_RESUME_MESSAGE: &str = "Your run was stopped by a process restart or crash; continue where you left off. Check git status and the effect of your last tool call before re-running anything with side effects. If your last tool call has no recorded result and you cannot establish whether it ran, do not repeat it: finish with a result that starts with \"BLOCKED:\" and names that tool call.";

#[derive(Clone, Debug, PartialEq)]
pub struct AutoResumePolicy {
    pub enabled: bool,
    pub max_attempts: u32,
    pub deadline_seconds: f64,
}

impl Default for AutoResumePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_attempts: MAX_AUTO_ATTEMPTS,
            deadline_seconds: DEFAULT_DEADLINE_MINUTES * 60.0,
        }
    }
}

impl AutoResumePolicy {
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    pub fn with_deadline_minutes(mut self, minutes: f64) -> Self {
        self.deadline_seconds = minutes.max(0.0) * 60.0;
        self
    }

    /// Why *attempts* automatic attempts must stop for *record*, or `None` while eligible.
    pub fn give_up_reason(&self, attempts: u32, first_stopped_at: f64, now: f64) -> Option<String> {
        if attempts >= self.max_attempts {
            return Some(format!(
                "gave up after {} automatic attempts",
                self.max_attempts
            ));
        }
        if now > first_stopped_at + self.deadline_seconds {
            return Some(format!(
                "gave up: the automatic-resume deadline ({} minutes after its first stop) passed",
                (self.deadline_seconds / 60.0).round()
            ));
        }
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoResumeReport {
    pub resumed: Vec<String>,
    pub gave_up: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_bounds_attempts_and_deadline() {
        let policy = AutoResumePolicy::enabled();
        assert!(policy.give_up_reason(0, 100.0, 101.0).is_none());
        assert!(
            policy
                .give_up_reason(2, 100.0, 101.0)
                .unwrap()
                .contains("2 automatic attempts")
        );
        let short = AutoResumePolicy::enabled().with_deadline_minutes(1.0);
        assert!(short.give_up_reason(0, 100.0, 161.0).is_some());
        assert!(short.give_up_reason(0, 100.0, 160.0).is_none());
    }
}
