//! Goal-mode handoff judge gate for Kanban lifecycle tools.
//!
//! As upstream (`hermes_cli/kanban.py`, `tools/kanban_tools.py` `_goal_gate`), the gate is
//! enforced only when a judge is reachable: a missing or failing judge is logged and allows
//! the handoff, because rejecting it would wedge every goal-mode task permanently. Any
//! verdict other than `done` still rejects. The judge is a trait so tests inject a
//! deterministic fake and the runtime can later plug an auxiliary model client without
//! changing the lifecycle gates.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use hermes_providers::auxiliary_client::AuxiliaryTaskClient;
use hermes_sqlite::Task;
use serde_json::Value;

pub const NO_GOAL_JUDGE_ERROR: &str = "no goal judge is configured";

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

pub type GoalJudgeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<GoalJudgement, String>> + Send + 'a>>;

/// Injectable goal judge. `goal` is the card title + body; `evidence` is the worker's
/// handoff summary/result.
pub trait GoalJudge: Send + Sync {
    fn judge(&self, goal: &str, evidence: &str) -> Result<GoalJudgement, String>;

    /// Async form used by the lifecycle tools. Existing synchronous fakes keep working through
    /// this default; production wraps the async auxiliary client here.
    fn judge_async<'a>(&'a self, goal: &'a str, evidence: &'a str) -> GoalJudgeFuture<'a> {
        Box::pin(async move { self.judge(goal, evidence) })
    }
}

/// Default judge: unavailable, so goal-mode handoffs are allowed ungated with a warning.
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

pub const PRODUCTION_GOAL_JUDGE_SYSTEM_PROMPT: &str = "You are a strict judge evaluating whether an autonomous Kanban worker has achieved the task goal. You receive the task goal (title + body) and the worker's handoff summary/evidence. Decide one of four verdicts: done (the goal and its acceptance criteria are fully satisfied with concrete evidence), blocked (the goal is genuinely unachievable or blocked on missing human input), continue (not done yet and a concrete next step exists), or wait (not done but waiting on async work). Reply ONLY with a single JSON object on one line: {\"verdict\": \"done|blocked|continue|wait\", \"reason\": \"<one sentence>\"}. The legacy shape {\"done\": true|false, \"reason\": \"...\"} is also accepted (true=done, false=continue).";

/// Production goal judge backed by the profile's `auxiliary.goal_judge` route (the shared
/// `AuxiliaryTaskClient` handles provider/model/base_url/key_cmd/extra_body/timeout and
/// configured fallback chains).
#[derive(Clone, Debug)]
pub struct ProductionGoalJudge {
    profile: PathBuf,
    session_id: Option<String>,
}

impl ProductionGoalJudge {
    pub fn new(profile: &Path, session_id: Option<String>) -> Self {
        Self {
            profile: profile.to_owned(),
            session_id,
        }
    }

    pub fn goal_judge_user_prompt(goal: &str, evidence: &str) -> String {
        let goal = truncate_chars(goal.trim(), 2000);
        let evidence = truncate_chars(evidence.trim(), 12_000);
        format!(
            "Goal:\n{goal}\n\nWorker handoff / evidence:\n{evidence}\n\nIs the goal satisfied — done, blocked, continue, or wait? Reply with one JSON object only."
        )
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut candidate = trimmed.to_owned();
    if candidate.starts_with("```") {
        let stripped = candidate.trim_matches('`');
        if let Some((_, rest)) = stripped.split_once('\n') {
            candidate = rest.trim().to_owned();
        } else {
            candidate = stripped.trim().to_owned();
        }
    }
    if let Ok(value) = serde_json::from_str::<Value>(&candidate)
        && value.is_object()
    {
        return Some(value);
    }
    let start = candidate.find('{')?;
    let end = candidate.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&candidate[start..=end]).ok()?;
    value.is_object().then_some(value)
}

/// Parse the judge's JSON reply, fail-open to `continue` on malformed output (upstream
/// `_parse_judge_response`). Wait without a target is downgraded to continue.
pub fn parse_goal_judge_response(raw: &str) -> GoalJudgement {
    if raw.trim().is_empty() {
        return GoalJudgement::new(GoalVerdict::Continue, "judge returned empty response");
    }
    let Some(data) = extract_json_object(raw) else {
        return GoalJudgement::new(
            GoalVerdict::Continue,
            format!(
                "judge reply was not JSON: {:?}",
                truncate_chars(raw.trim(), 200)
            ),
        );
    };
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("no reason provided")
        .to_owned();
    let verdict = match data.get("verdict").and_then(Value::as_str) {
        Some(raw) => match GoalVerdict::parse(raw) {
            Some(verdict) => verdict,
            None => GoalVerdict::Continue,
        },
        None => {
            let done = match data.get("done") {
                Some(Value::Bool(flag)) => *flag,
                Some(Value::String(text)) => matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "true" | "yes" | "1" | "done"
                ),
                Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
                _ => false,
            };
            if done {
                GoalVerdict::Done
            } else {
                GoalVerdict::Continue
            }
        }
    };
    if verdict != GoalVerdict::Wait {
        return GoalJudgement::new(verdict, reason);
    }
    let has_session = ["wait_on_session", "session_id", "wait_session"]
        .iter()
        .any(|key| {
            data.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        });
    let positive_int = |keys: &[&str]| {
        keys.iter().any(|key| {
            data.get(*key)
                .and_then(|value| {
                    value
                        .as_i64()
                        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                })
                .is_some_and(|value| value > 0)
        })
    };
    if has_session
        || positive_int(&["wait_on_pid", "pid", "wait_pid"])
        || positive_int(&["wait_for_seconds", "seconds", "wait_seconds"])
    {
        GoalJudgement::new(GoalVerdict::Wait, reason)
    } else {
        GoalJudgement::new(
            GoalVerdict::Continue,
            format!("{reason} (wait verdict had no target — continuing)"),
        )
    }
}

impl GoalJudge for ProductionGoalJudge {
    fn judge(&self, _goal: &str, _evidence: &str) -> Result<GoalJudgement, String> {
        Err("production goal judge requires the async lifecycle gate".to_owned())
    }

    fn judge_async<'a>(&'a self, goal: &'a str, evidence: &'a str) -> GoalJudgeFuture<'a> {
        Box::pin(async move {
            let client = AuxiliaryTaskClient::new(
                self.profile.clone(),
                self.session_id.clone(),
                "goal_judge",
            );
            let user_prompt = Self::goal_judge_user_prompt(goal, evidence);
            let reply = client
                .complete(Some(PRODUCTION_GOAL_JUDGE_SYSTEM_PROMPT), &user_prompt)
                .await
                .map_err(|error| format!("goal_judge auxiliary call failed: {error}"))?;
            Ok(parse_goal_judge_response(&reply))
        })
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
/// through untouched; a reachable judge must return `done` for goal-mode tasks,
/// and judge errors/unavailability are logged and allow the handoff.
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
    let judgement = match judge.judge(&goal, evidence.trim()) {
        Ok(judgement) => judgement,
        Err(error) => {
            warn_goal_judge_unavailable(task, handoff, &error);
            return Ok(());
        }
    };
    verdict_outcome(task, handoff, judgement)
}

/// Async form of [`enforce_goal_gate`] used by the model-facing lifecycle tools so the
/// production auxiliary judge never blocks the runtime thread.
pub async fn enforce_goal_gate_async(
    task: &Task,
    judge: &dyn GoalJudge,
    handoff: &str,
    evidence: &str,
) -> Result<(), String> {
    if !task.goal_mode {
        return Ok(());
    }
    let goal = goal_text(task);
    let judgement = match judge.judge_async(&goal, evidence.trim()).await {
        Ok(judgement) => judgement,
        Err(error) => {
            warn_goal_judge_unavailable(task, handoff, &error);
            return Ok(());
        }
    };
    verdict_outcome(task, handoff, judgement)
}

fn warn_goal_judge_unavailable(task: &Task, handoff: &str, error: &str) {
    eprintln!(
        "warning: goal judge unavailable ({error}); allowing {handoff} of goal_mode task {}",
        task.id
    );
}

fn verdict_outcome(task: &Task, handoff: &str, judgement: GoalJudgement) -> Result<(), String> {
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
