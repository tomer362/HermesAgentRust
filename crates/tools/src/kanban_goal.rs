//! Goal-mode handoff judge gate for Kanban lifecycle tools.
//!
//! Upstream (`hermes_cli/kanban.py`, `tools/kanban_tools.py`) fails OPEN when the
//! auxiliary goal judge is missing or unreachable. This bounded port instead fails
//! CLOSED: a `goal_mode` task may only complete or request review after an explicitly
//! injected judge returns `done`. The judge is a trait so tests inject a deterministic
//! fake and the runtime can later plug an auxiliary model client without changing the
//! lifecycle gates.

use hermes_sqlite::Task;

pub const NO_GOAL_JUDGE_ERROR: &str =
    "no goal judge is configured; goal_mode handoffs fail closed until a judge is injected";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalVerdict {
    Done,
    Blocked,
    Continue,
    Wait,
}

impl GoalVerdict {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "continue" => Some(Self::Continue),
            "wait" => Some(Self::Wait),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalJudgement {
    pub verdict: GoalVerdict,
    pub reason: String,
}

impl GoalJudgement {
    pub fn new(verdict: GoalVerdict, reason: impl Into<String>) -> Self {
        Self {
            verdict,
            reason: reason.into(),
        }
    }
}

/// Injectable goal judge. `goal` is the card title + body; `evidence` is the worker's
/// handoff summary/result.
pub trait GoalJudge: Send + Sync {
    fn judge(&self, goal: &str, evidence: &str) -> Result<GoalJudgement, String>;
}

/// Default judge: unavailable, so every goal-mode handoff is rejected (fail closed).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableGoalJudge;

impl GoalJudge for UnavailableGoalJudge {
    fn judge(&self, _goal: &str, _evidence: &str) -> Result<GoalJudgement, String> {
        Err(NO_GOAL_JUDGE_ERROR.to_owned())
    }
}

/// Closure-backed judge for deterministic fakes and simple adapters.
pub struct FnGoalJudge<F>(pub F);

impl<F> GoalJudge for FnGoalJudge<F>
where
    F: for<'a, 'b> Fn(&'a str, &'b str) -> GoalJudgement + Send + Sync,
{
    fn judge(&self, goal: &str, evidence: &str) -> Result<GoalJudgement, String> {
        Ok((self.0)(goal, evidence))
    }
}

pub fn goal_text(task: &Task) -> String {
    let body = task.body.as_deref().unwrap_or_default().trim();
    if body.is_empty() {
        task.title.clone()
    } else {
        format!("{}\n\n{}", task.title, body)
    }
}

/// Enforce the goal-mode gate for `complete` / `request_review`. Non-goal tasks pass
/// through untouched; goal-mode tasks require an explicit `done` verdict, and judge
/// errors/unavailability reject fail-closed.
pub fn enforce_goal_gate(
    task: &Task,
    judge: &dyn GoalJudge,
    handoff: &str,
    evidence: &str,
) -> Result<(), String> {
    if !task.goal_mode {
        return Ok(());
    }
    let goal = goal_text(task);
    let judgement = judge.judge(&goal, evidence.trim()).map_err(|error| {
        format!(
            "Goal {handoff} rejected (fail-closed): goal judge unavailable: {error}. The task was not changed."
        )
    })?;
    match judgement.verdict {
        GoalVerdict::Done => Ok(()),
        GoalVerdict::Blocked => Err(format!(
            "Goal {handoff} rejected: judge ruled the goal unachievable — {}. The task will NOT change silently. Re-scope the task or record the block with kanban_block and hand the decision to a human / reviewer.",
            judgement.reason
        )),
        GoalVerdict::Continue | GoalVerdict::Wait => Err(format!(
            "Goal {handoff} rejected by judge: {}. Provide acceptance evidence matching the task's criteria, or create continuation tasks with parents=[{}] and keep this task alive.",
            judgement.reason, task.id
        )),
    }
}
