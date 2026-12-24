//! Persistent standing goals, continuation decisions and the deterministic safety gates.
//!
//! Bounded Rust port of `hermes_cli/goals.py` and the goal side of `hermes_cli/loops.py` at
//! upstream `403e21026342e4fb5856fee10926213e10b9e678`: quality gates run before the judge,
//! the judge is injectable and fails open, wait barriers park the loop without burning turns,
//! judge parse/transport failures auto-pause, and the loop/heartbeat idle gates defer to an
//! active, unparked goal. State rows keep upstream's `goal:<session_id>` `state_meta` JSON shape
//! so existing CLI/RPC rows load unchanged.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::clock::Clock;
use crate::state_meta::StateMetaStore;
use crate::{Model, Session, ToolDispatcher, TurnError, TurnInput, TurnLimits, run_turn};

pub const DEFAULT_MAX_TURNS: usize = 20;
pub const DEFAULT_GATE_TIMEOUT_SECONDS: u64 = 300;
pub const DEFAULT_GATE_MAX_RETRIES: u32 = 3;
pub const DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES: u32 = 3;
pub const DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES: u32 = 5;
pub const MAX_BARRIER_WAIT_S: f64 = 30.0 * 60.0;
const GATE_OUTPUT_TAIL_CHARS: usize = 3000;
const JUDGE_RESPONSE_SNIPPET_CHARS: usize = 4000;
const GOAL_REPASTE_MIN_CHARS: usize = 400;
const GOAL_REPASTE_MIN_SHARE: f64 = 0.8;

pub const CONTINUATION_PROMPT_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nContinue working toward this goal. Take the next concrete step. If you believe the goal is complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop.";
pub const CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nCompletion contract:\n{contract_block}\n\nContinue working toward the outcome above. Take the next concrete step. Stay within the stated boundaries and do not violate the constraints. Before claiming the goal is done, satisfy the Verification criterion and show the concrete evidence (command output, file contents, test result). If you hit the stated stop condition or are otherwise blocked and need user input, say so clearly and stop.";
pub const CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nAdditional criteria the user added mid-loop:\n{subgoals_block}\n\nContinue working toward the goal AND all additional criteria. Take the next concrete step. If you believe the goal and every additional criterion are complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop.";
pub const CONTINUATION_PROMPT_GATE_FAILED_TEMPLATE: &str = "[Continuing toward your standing goal — a quality gate failed]\nGoal: {goal}\n\nThe quality gate command below must pass before this goal can be declared done, and it just failed (attempt {attempt}/{max_retries}):\n  $ {command}\nExit code: {exit_code}\nOutput (tail):\n```\n{output}\n```\n\nFix the underlying problem so this gate passes, then re-run it to confirm. Do not declare the goal complete while any gate fails. If the gate itself is wrong or cannot pass, say so clearly and stop.";
pub const GOAL_ALREADY_SEEN_KICK: &str =
    "[Goal set] Continue with the goal you were just given; there is no need to re-read it.";

pub const JUDGE_SYSTEM_PROMPT: &str = "You are a strict judge evaluating whether an autonomous agent has achieved a user's stated goal. Decide one of four verdicts: DONE (the goal is fully satisfied with concrete evidence), BLOCKED (genuinely unachievable or needs user input), WAIT (not done, gated on a running process or a fixed backoff), or CONTINUE (not done, a concrete next step exists). Reply ONLY with a single JSON object on one line: {\"verdict\": \"done|blocked|continue|wait\", \"reason\": \"...\"} plus wait_on_session/wait_on_pid/wait_for_seconds for WAIT. The legacy shape {\"done\": true|false, \"reason\": \"...\"} is still accepted.";

/// System prompt for `/goal draft <objective>` (upstream `DRAFT_CONTRACT_SYSTEM_PROMPT`).
pub const DRAFT_CONTRACT_SYSTEM_PROMPT: &str = "You turn a user's plain-language objective into a structured completion contract for an autonomous coding agent. The contract has five fields:\n- outcome: the single end state that must be true when done\n- verification: the specific test / command / artifact that PROVES the outcome (must be concrete and checkable)\n- constraints: what must NOT change or regress\n- boundaries: which files, dirs, tools, or systems are in scope\n- stop_when: the condition under which the agent should stop and ask for human input instead of pushing on\n\nInfer sensible, specific values from the objective and any project context implied by it. Prefer concrete verification (a named test command, a build, a benchmark) over vague phrases. Keep each field to one or two sentences. If a field genuinely cannot be inferred, use an empty string for it.\n\nReply ONLY with a single JSON object on one line:\n{\"outcome\": \"...\", \"verification\": \"...\", \"constraints\": \"...\", \"boundaries\": \"...\", \"stop_when\": \"...\"}";

/// User-role content for `/goal draft` (upstream `draft_contract` truncates at 4000 chars).
pub fn draft_contract_prompt(objective: &str) -> String {
    format!("Objective:\n{}", truncate(objective.trim(), 4000))
}

/// Parse the judge-model JSON contract reply; `None` when absent, malformed or empty.
pub fn parse_drafted_contract(raw: &str) -> Option<GoalContract> {
    let data = extract_json_object(raw)?;
    let value = Value::Object(data);
    let contract = GoalContract::from_value(Some(&value));
    (!contract.is_empty()).then_some(contract)
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct GoalContract {
    pub outcome: String,
    pub verification: String,
    pub constraints: String,
    pub boundaries: String,
    pub stop_when: String,
}

impl GoalContract {
    pub fn is_empty(&self) -> bool {
        self.outcome.trim().is_empty()
            && self.verification.trim().is_empty()
            && self.constraints.trim().is_empty()
            && self.boundaries.trim().is_empty()
            && self.stop_when.trim().is_empty()
    }

    pub fn from_value(data: Option<&Value>) -> Self {
        let Some(object) = data.and_then(Value::as_object) else {
            return Self::default();
        };
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        Self {
            outcome: text("outcome"),
            verification: text("verification"),
            constraints: text("constraints"),
            boundaries: text("boundaries"),
            stop_when: text("stop_when"),
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn render_block(&self) -> String {
        let fields = [
            ("Outcome", &self.outcome),
            ("Verification", &self.verification),
            ("Constraints", &self.constraints),
            ("Boundaries", &self.boundaries),
            ("Stop when blocked", &self.stop_when),
        ];
        fields
            .into_iter()
            .filter(|(_, value)| !value.trim().is_empty())
            .map(|(label, value)| format!("- {label}: {}", value.trim()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Split a goal into a headline and a completion contract from inline `field: value` lines.
pub fn parse_contract(text: &str) -> (String, GoalContract) {
    if text.is_empty() {
        return (String::new(), GoalContract::default());
    }
    let mut headline = Vec::new();
    let mut fields = GoalContract::default();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((prefix, value)) = line.split_once(':') {
            let value = value.trim();
            let key = prefix.trim().to_ascii_lowercase();
            let target = match key.as_str() {
                "outcome" | "goal" | "done" | "done when" => Some(&mut fields.outcome),
                "verification" | "verify" | "verified by" | "evidence" | "proof" => {
                    Some(&mut fields.verification)
                }
                "constraints" | "constraint" | "preserve" | "must not" | "do not change" => {
                    Some(&mut fields.constraints)
                }
                "boundaries" | "boundary" | "scope" | "allowed" | "files" => {
                    Some(&mut fields.boundaries)
                }
                "stop when" | "stop_when" | "blocked" | "stop if blocked" | "give up when" => {
                    Some(&mut fields.stop_when)
                }
                _ => None,
            };
            if let Some(target) = target
                && !value.is_empty()
            {
                if !target.is_empty() {
                    target.push(' ');
                }
                target.push_str(value);
                continue;
            }
        }
        headline.push(line);
    }
    (headline.join(" ").trim().to_owned(), fields)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct GoalGate {
    pub command: String,
    pub timeout_seconds: u64,
    pub max_retries: u32,
    pub attempts: u32,
    pub last_exit_code: Option<i64>,
    pub last_output_tail: String,
}

impl Default for GoalGate {
    fn default() -> Self {
        Self {
            command: String::new(),
            timeout_seconds: DEFAULT_GATE_TIMEOUT_SECONDS,
            max_retries: DEFAULT_GATE_MAX_RETRIES,
            attempts: 0,
            last_exit_code: None,
            last_output_tail: String::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct GoalState {
    pub goal: String,
    pub status: String,
    pub turns_used: u32,
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    pub created_at: f64,
    pub last_turn_at: f64,
    pub last_verdict: Option<String>,
    pub last_reason: Option<String>,
    pub paused_reason: Option<String>,
    pub consecutive_parse_failures: u32,
    pub consecutive_transport_failures: u32,
    pub subgoals: Vec<String>,
    pub waiting_on_pid: Option<u32>,
    pub waiting_on_session: Option<String>,
    pub waiting_until: f64,
    pub waiting_on_delegations: usize,
    pub waiting_reason: Option<String>,
    pub waiting_since: f64,
    pub contract: GoalContract,
    pub gates: Vec<GoalGate>,
}

fn default_max_turns() -> u32 {
    DEFAULT_MAX_TURNS as u32
}

impl Default for GoalState {
    fn default() -> Self {
        Self {
            goal: String::new(),
            status: "active".to_owned(),
            turns_used: 0,
            max_turns: default_max_turns(),
            created_at: 0.0,
            last_turn_at: 0.0,
            last_verdict: None,
            last_reason: None,
            paused_reason: None,
            consecutive_parse_failures: 0,
            consecutive_transport_failures: 0,
            subgoals: Vec::new(),
            waiting_on_pid: None,
            waiting_on_session: None,
            waiting_until: 0.0,
            waiting_on_delegations: 0,
            waiting_reason: None,
            waiting_since: 0.0,
            contract: GoalContract::default(),
            gates: Vec::new(),
        }
    }
}

impl GoalState {
    pub fn from_json(raw: &str) -> Result<Self, String> {
        let mut state: Self = serde_json::from_str(raw).map_err(|error| error.to_string())?;
        state.status = state.status.trim().to_ascii_lowercase();
        if state.status.is_empty() {
            state.status = "active".to_owned();
        }
        state.subgoals = state
            .subgoals
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        state.gates = state
            .gates
            .into_iter()
            .filter(|gate| !gate.command.trim().is_empty())
            .map(|mut gate| {
                gate.command = gate.command.trim().to_owned();
                if gate.timeout_seconds == 0 {
                    gate.timeout_seconds = DEFAULT_GATE_TIMEOUT_SECONDS;
                }
                if gate.max_retries == 0 {
                    gate.max_retries = DEFAULT_GATE_MAX_RETRIES;
                }
                gate
            })
            .collect();
        Ok(state)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn has_contract(&self) -> bool {
        !self.contract.is_empty()
    }

    pub fn render_subgoals_block(&self) -> String {
        self.subgoals
            .iter()
            .enumerate()
            .map(|(index, text)| format!("- {}. {text}", index + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn clear_wait(&mut self) {
        self.waiting_on_pid = None;
        self.waiting_on_session = None;
        self.waiting_until = 0.0;
        self.waiting_on_delegations = 0;
        self.waiting_reason = None;
        self.waiting_since = 0.0;
    }

    pub fn add_subgoal(&mut self, text: &str) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("subgoal text is empty".to_owned());
        }
        self.subgoals.push(text.to_owned());
        Ok(text.to_owned())
    }

    pub fn remove_subgoal(&mut self, index_1based: usize) -> Result<String, String> {
        if index_1based == 0 || index_1based > self.subgoals.len() {
            return Err(format!("index out of range (1..{})", self.subgoals.len()));
        }
        Ok(self.subgoals.remove(index_1based - 1))
    }

    pub fn clear_subgoals(&mut self) -> usize {
        let count = self.subgoals.len();
        self.subgoals.clear();
        count
    }

    pub fn add_gate(
        &mut self,
        command: &str,
        timeout_seconds: Option<u64>,
        max_retries: Option<u32>,
    ) -> Result<GoalGate, String> {
        let command = command.trim();
        if command.is_empty() {
            return Err("gate command is empty".to_owned());
        }
        let gate = GoalGate {
            command: command.to_owned(),
            timeout_seconds: timeout_seconds
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_GATE_TIMEOUT_SECONDS),
            max_retries: max_retries
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_GATE_MAX_RETRIES),
            ..GoalGate::default()
        };
        self.gates.push(gate.clone());
        Ok(gate)
    }

    pub fn remove_gate(&mut self, index_1based: usize) -> Result<String, String> {
        if index_1based == 0 || index_1based > self.gates.len() {
            return Err(format!("index out of range (1..{})", self.gates.len()));
        }
        Ok(self.gates.remove(index_1based - 1).command)
    }

    pub fn clear_gates(&mut self) -> usize {
        let count = self.gates.len();
        self.gates.clear();
        count
    }
}

// ── Judge seam ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundProcess {
    pub pid: Option<u32>,
    pub session_id: Option<String>,
    pub command: String,
    pub status: String,
    pub uptime_seconds: Option<u64>,
    pub watch_patterns: Option<String>,
    pub watch_hit: bool,
    pub notify_on_complete: bool,
    pub output_preview: String,
}

impl BackgroundProcess {
    fn render_line(&self) -> Option<String> {
        if self.status == "exited" || self.pid.is_none() {
            return None;
        }
        let pid = self.pid?;
        let command = truncate(self.command.replace('\n', " ").trim(), 120);
        let tail = truncate(self.output_preview.replace('\n', " ").trim(), 120);
        let mut line = format!("- pid {pid}");
        if let Some(session) = self
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            line.push_str(&format!(" / session {session}"));
        }
        line.push_str(&format!(": {command}"));
        if let Some(uptime) = self.uptime_seconds {
            line.push_str(&format!(" (running {uptime}s)"));
        }
        if let Some(patterns) = self
            .watch_patterns
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            line.push_str(&format!(
                " | watch_patterns={patterns}{}",
                if self.watch_hit {
                    " [already matched]"
                } else {
                    ""
                }
            ));
        } else if self.notify_on_complete {
            line.push_str(" | notify_on_complete");
        }
        if !tail.is_empty() {
            line.push_str(&format!(" | recent output: {tail}"));
        }
        Some(line)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalVerdict {
    Done,
    Blocked,
    Continue,
    Wait,
    Skipped,
}

impl GoalVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Continue => "continue",
            Self::Wait => "wait",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "continue" => Some(Self::Continue),
            "wait" => Some(Self::Wait),
            "skipped" => Some(Self::Skipped),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitDirective {
    Session(String),
    Pid(u32),
    Seconds(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedJudgeResponse {
    pub verdict: GoalVerdict,
    pub reason: String,
    pub parse_failed: bool,
    pub wait_directive: Option<WaitDirective>,
}

pub struct GoalJudgeRequest<'a> {
    pub goal: &'a str,
    pub last_response: &'a str,
    pub subgoals: &'a [String],
    pub contract: Option<&'a GoalContract>,
    pub background: &'a [BackgroundProcess],
    pub active_delegations: usize,
    pub now: f64,
}

impl GoalJudgeRequest<'_> {
    pub fn render_background_block(&self) -> String {
        let lines: Vec<String> = self
            .background
            .iter()
            .filter_map(BackgroundProcess::render_line)
            .collect();
        let mut block = if lines.is_empty() {
            String::new()
        } else {
            format!(
                "Background processes the agent currently has running (it may be waiting on one of these):\n{}\n\n",
                lines.join("\n")
            )
        };
        if self.active_delegations > 0 {
            block.push_str(&format!(
                "Active delegations: the agent has {} delegated subagent batch(es) still running; their results are delivered to it automatically when they finish.\n\n",
                self.active_delegations
            ));
        }
        block
    }

    pub fn user_prompt(&self) -> String {
        let goal = truncate(self.goal.trim(), 2000);
        let response = truncate(self.last_response.trim(), JUDGE_RESPONSE_SNIPPET_CHARS);
        let background = self.render_background_block();
        let time = self.now as i64;
        let mut prompt = format!("Goal:\n{goal}\n\n");
        if let Some(contract) = self.contract.filter(|contract| !contract.is_empty()) {
            let mut contract_block = contract.render_block();
            if !self.subgoals.is_empty() {
                contract_block.push('\n');
                for (index, text) in self.subgoals.iter().enumerate() {
                    contract_block.push_str(&format!("- Extra criterion {}: {text}\n", index + 1));
                }
            }
            prompt.push_str(&format!(
                "Completion contract (the authoritative definition of done):\n{}\n\n",
                truncate(contract_block.trim_end(), 2500)
            ));
            prompt.push_str(&format!(
                "Agent's most recent response:\n{response}\n\n{background}"
            ));
            prompt.push_str(&format!(
                "Current time: {time}\n\nDecision rules:\n- The goal is DONE only when the Verification criterion is satisfied AND the response shows concrete evidence.\n- If any stated Constraint was violated, the goal is NOT done — CONTINUE.\n- If waiting on a listed background process, return WAIT on that process.\n- If genuinely unachievable or hitting the Stop condition, return BLOCKED.\n- Otherwise CONTINUE.\n\nIs the goal satisfied per its completion contract — done, blocked, continue, or wait?"
            ));
        } else if !self.subgoals.is_empty() {
            let block = self
                .subgoals
                .iter()
                .enumerate()
                .map(|(index, text)| format!("- {}. {text}", index + 1))
                .collect::<Vec<_>>()
                .join("\n");
            prompt.push_str(&format!(
                "Additional criteria the user added mid-loop (all must also be satisfied for the goal to be DONE):\n{}\n\n",
                truncate(&block, 2000)
            ));
            prompt.push_str(&format!(
                "Agent's most recent response:\n{response}\n\n{background}Current time: {time}\n\nDecision: For each numbered criterion above, find concrete evidence in the agent's response that the criterion is satisfied. If ANY criterion lacks specific evidence, the goal is NOT done — return CONTINUE (or WAIT if blocked on a listed background process).\n\nIs the goal AND every additional criterion satisfied?"
            ));
        } else {
            prompt.push_str(&format!(
                "Agent's most recent response:\n{response}\n\n{background}Current time: {time}\n\nIs the goal satisfied — done, blocked, continue, or wait?"
            ));
        }
        prompt
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JudgeError {
    pub message: String,
    pub transport: bool,
}

impl JudgeError {
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transport: true,
        }
    }

    pub fn parse(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transport: false,
        }
    }
}

pub trait GoalJudge: Send + Sync {
    /// Return the judge model's raw reply text. Transport/API failures are `Err` (tracked
    /// separately from parse failures); unusable output is `Ok(non_json)`.
    fn judge(&self, request: &GoalJudgeRequest<'_>) -> Result<String, JudgeError>;
}

/// Async judge seam used by production hosts (the auxiliary model call is async). The same
/// prompt text a synchronous [`GoalJudge`] would receive is passed as `(system, user)`.
#[async_trait::async_trait]
pub trait AsyncGoalJudge: Send + Sync {
    async fn judge_prompt(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, JudgeError>;
}

pub struct FnAsyncGoalJudge<F>(pub F);

#[async_trait::async_trait]
impl<F, Fut> AsyncGoalJudge for FnAsyncGoalJudge<F>
where
    F: Fn(String, String) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<String, JudgeError>> + Send,
{
    async fn judge_prompt(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, JudgeError> {
        (self.0)(system_prompt.to_owned(), user_prompt.to_owned()).await
    }
}

pub struct FnGoalJudge<F>(pub F);

impl<F> GoalJudge for FnGoalJudge<F>
where
    F: for<'a> Fn(&GoalJudgeRequest<'a>) -> Result<String, JudgeError> + Send + Sync,
{
    fn judge(&self, request: &GoalJudgeRequest<'_>) -> Result<String, JudgeError> {
        (self.0)(request)
    }
}

/// Default judge: unavailable and fails open to continue (counted as a transport failure).
#[derive(Default)]
pub struct UnavailableGoalJudge;

impl GoalJudge for UnavailableGoalJudge {
    fn judge(&self, _request: &GoalJudgeRequest<'_>) -> Result<String, JudgeError> {
        Err(JudgeError::transport(
            "goal_judge auxiliary client unavailable",
        ))
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("… [truncated]");
    out
}

fn extract_json_object(raw: &str) -> Option<serde_json::Map<String, Value>> {
    let mut text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if text.starts_with("```") {
        text = text.trim_matches('`');
        if let Some(index) = text.find('\n') {
            text = &text[index + 1..];
        }
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) {
        return Some(map);
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    match serde_json::from_str::<Value>(&text[start..=end]) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Parse a judge reply fail-open. Accepts both `{"verdict": ...}` and legacy
/// `{"done": bool}`; a `wait` verdict without a target downgrades to `continue`.
pub fn parse_judge_response(raw: &str) -> ParsedJudgeResponse {
    if raw.trim().is_empty() {
        return ParsedJudgeResponse {
            verdict: GoalVerdict::Continue,
            reason: "judge returned empty response".to_owned(),
            parse_failed: true,
            wait_directive: None,
        };
    }
    let Some(data) = extract_json_object(raw) else {
        return ParsedJudgeResponse {
            verdict: GoalVerdict::Continue,
            reason: format!("judge reply was not JSON: {:?}", truncate(raw.trim(), 200)),
            parse_failed: true,
            wait_directive: None,
        };
    };
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("no reason provided")
        .to_owned();
    let verdict = if let Some(verdict) = data.get("verdict").and_then(Value::as_str) {
        GoalVerdict::parse(verdict).unwrap_or(GoalVerdict::Continue)
    } else {
        let done = match data.get("done") {
            Some(Value::String(text)) => {
                matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "true" | "yes" | "1" | "done"
                )
            }
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(number)) => number.as_i64().is_some_and(|n| n != 0),
            _ => false,
        };
        if done {
            GoalVerdict::Done
        } else {
            GoalVerdict::Continue
        }
    };
    if verdict != GoalVerdict::Wait {
        return ParsedJudgeResponse {
            verdict,
            reason,
            parse_failed: false,
            wait_directive: None,
        };
    }

    let first_int = |keys: &[&str]| -> Option<u64> {
        for key in keys {
            let Some(value) = data.get(*key) else {
                continue;
            };
            let parsed = match value {
                Value::Number(number) => number
                    .as_u64()
                    .or_else(|| number.as_f64().filter(|f| *f > 0.0).map(|f| f as u64)),
                Value::String(text) => text.trim().parse::<u64>().ok(),
                _ => None,
            };
            if let Some(value) = parsed.filter(|value| *value > 0) {
                return Some(value);
            }
        }
        None
    };
    for key in ["wait_on_session", "session_id", "wait_session"] {
        if let Some(session) = data
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|session| !session.is_empty())
        {
            return ParsedJudgeResponse {
                verdict: GoalVerdict::Wait,
                reason,
                parse_failed: false,
                wait_directive: Some(WaitDirective::Session(session.to_owned())),
            };
        }
    }
    if let Some(pid) = first_int(&["wait_on_pid", "pid", "wait_pid"])
        && pid <= u32::MAX as u64
    {
        return ParsedJudgeResponse {
            verdict: GoalVerdict::Wait,
            reason,
            parse_failed: false,
            wait_directive: Some(WaitDirective::Pid(pid as u32)),
        };
    }
    if let Some(seconds) = first_int(&["wait_for_seconds", "seconds", "wait_seconds"]) {
        return ParsedJudgeResponse {
            verdict: GoalVerdict::Wait,
            reason,
            parse_failed: false,
            wait_directive: Some(WaitDirective::Seconds(seconds)),
        };
    }
    ParsedJudgeResponse {
        verdict: GoalVerdict::Continue,
        reason: format!("{reason} (wait verdict had no target — continuing)"),
        parse_failed: false,
        wait_directive: None,
    }
}

// ── Quality gates ──────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateResult {
    pub passed: bool,
    pub exit_code: i64,
    pub output_tail: String,
}

pub trait GateRunner: Send + Sync {
    fn run(&self, command: &str, timeout_seconds: u64) -> GateResult;
}

pub struct FnGateRunner<F>(pub F);

impl<F> GateRunner for FnGateRunner<F>
where
    F: Fn(&str, u64) -> GateResult + Send + Sync,
{
    fn run(&self, command: &str, timeout_seconds: u64) -> GateResult {
        (self.0)(command, timeout_seconds)
    }
}

/// Real shell gate runner. Cross-platform (`sh -c` / `cmd /C`), bound output tail and timeout.
#[derive(Default)]
pub struct SystemGateRunner;

impl GateRunner for SystemGateRunner {
    fn run(&self, command: &str, timeout_seconds: u64) -> GateResult {
        use std::io::Read;
        use std::process::{Command, Stdio};

        #[cfg(windows)]
        let mut child = Command::new("cmd")
            .args(["/C", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        #[cfg(not(windows))]
        let mut child = Command::new("sh")
            .args(["-c", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        if let Err(error) = &mut child {
            return GateResult {
                passed: false,
                exit_code: -1,
                output_tail: format!("[gate could not run: {error}]"),
            };
        }
        let mut child = child.expect("checked above");
        let stdout = child.stdout.take().map(|mut stream| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes);
                bytes
            })
        });
        let stderr = child.stderr.take().map(|mut stream| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes);
                bytes
            })
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_seconds.max(1));
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        let out = stdout
            .and_then(|handle| handle.join().ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let err = stderr
            .and_then(|handle| handle.join().ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let mut combined = out;
        if !err.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&err);
        }
        if timed_out {
            combined.push_str(&format!("\n[gate timed out after {timeout_seconds}s]"));
        }
        let tail = combined
            .chars()
            .rev()
            .take(GATE_OUTPUT_TAIL_CHARS)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let exit_code = if timed_out {
            -1
        } else {
            status
                .and_then(|status| status.code())
                .map(i64::from)
                .unwrap_or(-1)
        };
        GateResult {
            passed: !timed_out && exit_code == 0,
            exit_code,
            output_tail: tail,
        }
    }
}

/// Convenience upstream-compatible gate helper: returns `(passed, exit_code, output_tail)`.
pub fn run_gate(gate: &GoalGate, runner: &dyn GateRunner) -> GateResult {
    runner.run(&gate.command, gate.timeout_seconds)
}

// ── Process probes / wait barrier ──────────────────────────────────────────────────────────

pub trait GoalProbes: Send + Sync {
    fn pid_alive(&self, _pid: u32) -> bool {
        false
    }

    fn session_waiting(&self, _session_id: &str) -> bool {
        false
    }

    fn active_delegations(&self, _session_id: &str) -> usize {
        0
    }
}

/// Fail-safe probes: no process observation (barriers on dead/unobservable targets lift).
#[derive(Default)]
pub struct UnavailableProbes;

impl GoalProbes for UnavailableProbes {}

/// Local-process liveness via the OS command line (`kill -0` on Unix, `tasklist` on Windows).
/// Session-barrier and delegation probes stay fail-safe false/0 until a process registry plugs
/// in its own [`GoalProbes`] implementation.
#[derive(Default)]
pub struct SystemProbes;

impl GoalProbes for SystemProbes {
    fn pid_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(windows)]
        {
            use std::process::Command;
            Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .is_ok_and(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout)
                            .split_whitespace()
                            .any(|word| word == pid.to_string())
                })
        }
        #[cfg(not(windows))]
        {
            use std::process::Command;
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .is_ok_and(|status| status.success())
        }
    }
}

pub struct FakeProbes {
    pub alive_pids: HashSet<u32>,
    pub waiting_sessions: HashSet<String>,
    pub active_delegations: usize,
}

impl FakeProbes {
    pub fn new() -> Self {
        Self {
            alive_pids: HashSet::new(),
            waiting_sessions: HashSet::new(),
            active_delegations: 0,
        }
    }
}

impl Default for FakeProbes {
    fn default() -> Self {
        Self::new()
    }
}

impl GoalProbes for FakeProbes {
    fn pid_alive(&self, pid: u32) -> bool {
        self.alive_pids.contains(&pid)
    }

    fn session_waiting(&self, session_id: &str) -> bool {
        self.waiting_sessions.contains(session_id)
    }

    fn active_delegations(&self, _session_id: &str) -> usize {
        self.active_delegations
    }
}

// ── Decisions + manager ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GoalDecision {
    pub status: Option<String>,
    pub should_continue: bool,
    pub continuation_prompt: Option<String>,
    pub verdict: String,
    pub reason: String,
    pub message: String,
}

impl GoalDecision {
    fn new(
        status: Option<&str>,
        should_continue: bool,
        continuation_prompt: Option<String>,
        verdict: &str,
        reason: &str,
        message: &str,
    ) -> Self {
        Self {
            status: status.map(str::to_owned),
            should_continue,
            continuation_prompt,
            verdict: verdict.to_owned(),
            reason: reason.to_owned(),
            message: message.to_owned(),
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

struct JudgePrompt {
    goal: String,
    last_response: String,
    subgoals: Vec<String>,
    contract: Option<GoalContract>,
    background: Vec<BackgroundProcess>,
    active_delegations: usize,
    now: f64,
    user_prompt: String,
}

impl JudgePrompt {
    fn request(&self) -> GoalJudgeRequest<'_> {
        GoalJudgeRequest {
            goal: &self.goal,
            last_response: &self.last_response,
            subgoals: &self.subgoals,
            contract: self.contract.as_ref(),
            background: &self.background,
            active_delegations: self.active_delegations,
            now: self.now,
        }
    }
}

enum EvalBoundary {
    Decision(GoalDecision),
    Skipped {
        verdict: GoalVerdict,
        reason: String,
    },
    Judge(JudgePrompt),
}

/// Per-session goal state + continuation decisions. State is persisted under upstream's
/// `goal:<session_id>` key; the clock, probes, judge and gate runner are all injectable.
pub struct GoalManager {
    session_id: String,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    probes: Arc<dyn GoalProbes>,
    default_max_turns: usize,
    state: Option<GoalState>,
}

impl GoalManager {
    pub fn new(
        session_id: impl Into<String>,
        store: Arc<dyn StateMetaStore>,
        clock: Arc<dyn Clock>,
        probes: Arc<dyn GoalProbes>,
    ) -> Self {
        let session_id = session_id.into();
        let state = load_goal(&*store, &session_id);
        Self {
            session_id,
            store,
            clock,
            probes,
            default_max_turns: DEFAULT_MAX_TURNS,
            state,
        }
    }

    pub fn with_default_max_turns(mut self, max_turns: usize) -> Self {
        self.default_max_turns = if max_turns > 0 {
            max_turns
        } else {
            DEFAULT_MAX_TURNS
        };
        self
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn refresh(&mut self) {
        self.state = load_goal(&*self.store, &self.session_id);
    }

    pub fn state(&self) -> Option<&GoalState> {
        self.state.as_ref()
    }

    pub fn is_active(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == "active")
    }

    pub fn has_goal(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| matches!(state.status.as_str(), "active" | "paused"))
    }

    pub fn has_contract(&self) -> bool {
        self.state.as_ref().is_some_and(GoalState::has_contract)
    }

    fn save(&mut self) {
        if let Some(state) = &self.state {
            let _ = self
                .store
                .set(&meta_key(&self.session_id), &state.to_json());
        }
    }

    fn require_goal(&mut self) -> Result<&mut GoalState, String> {
        if !self.has_goal() {
            return Err("no active goal".to_owned());
        }
        Ok(self.state.as_mut().expect("checked has_goal"))
    }

    fn require_active(&mut self) -> Result<&mut GoalState, String> {
        if !self.is_active() {
            return Err("no active goal to park".to_owned());
        }
        Ok(self.state.as_mut().expect("checked is_active"))
    }

    pub fn status_line(&mut self) -> String {
        if self.is_waiting() {
            let state = self.state.as_ref().expect("waiting implies active state");
            let meta = status_meta(state);
            let target = if let Some(session) = &state.waiting_on_session {
                formatter_wait_reason(state, format!("session {session}"))
            } else if let Some(pid) = state.waiting_on_pid {
                formatter_wait_reason(state, format!("pid {pid}"))
            } else {
                let remaining = (state.waiting_until - self.clock.now()).max(0.0) as i64;
                formatter_wait_reason(state, format!("{remaining}s remaining"))
            };
            return format!("⏳ Goal (parked — {target}, {meta}): {}", state.goal);
        }
        let Some(state) = &self.state else {
            return "No active goal. Set one with /goal <text>.".to_owned();
        };
        if state.status == "cleared" {
            return "No active goal. Set one with /goal <text>.".to_owned();
        }
        let meta = status_meta(state);
        match state.status.as_str() {
            "active" => format!("⊙ Goal (active, {meta}): {}", state.goal),
            "paused" => {
                let extra = state
                    .paused_reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())
                    .map(|reason| format!(" — {reason}"))
                    .unwrap_or_default();
                format!("⏸ Goal (paused, {meta}{extra}): {}", state.goal)
            }
            "done" => format!("✓ Goal done ({meta}): {}", state.goal),
            other => format!("Goal ({other}, {meta}): {}", state.goal),
        }
    }

    pub fn set(
        &mut self,
        goal: &str,
        max_turns: Option<usize>,
        contract: Option<GoalContract>,
    ) -> Result<GoalState, String> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err("goal text is empty".to_owned());
        }
        let max_turns = max_turns
            .filter(|turns| *turns > 0)
            .unwrap_or(self.default_max_turns);
        self.state = Some(GoalState {
            goal: goal.to_owned(),
            status: "active".to_owned(),
            max_turns: max_turns.min(u32::MAX as usize) as u32,
            created_at: self.clock.now(),
            last_turn_at: 0.0,
            contract: contract.unwrap_or_default(),
            ..GoalState::default()
        });
        self.save();
        Ok(self.state.clone().expect("set above"))
    }

    pub fn set_contract(&mut self, contract: GoalContract) -> Option<GoalState> {
        let state = self.state.as_mut()?;
        state.contract = contract;
        self.save();
        self.state.clone()
    }

    pub fn pause(&mut self, reason: &str) -> Option<GoalState> {
        let state = self.state.as_mut()?;
        state.status = "paused".to_owned();
        state.paused_reason = Some(reason.to_owned());
        state.clear_wait();
        self.save();
        self.state.clone()
    }

    pub fn resume(&mut self, reset_budget: bool) -> Option<GoalState> {
        let state = self.state.as_mut()?;
        if state.status == "cleared" {
            return None;
        }
        state.status = "active".to_owned();
        state.paused_reason = None;
        state.clear_wait();
        if reset_budget {
            state.turns_used = 0;
        }
        self.save();
        self.state.clone()
    }

    pub fn clear(&mut self) -> Option<GoalState> {
        let state = self.state.as_mut()?;
        state.status = "cleared".to_owned();
        self.save();
        self.state = None;
        None
    }

    pub fn mark_done(&mut self, reason: &str) {
        if let Some(state) = self.state.as_mut() {
            state.status = "done".to_owned();
            state.last_verdict = Some("done".to_owned());
            state.last_reason = Some(reason.to_owned());
            self.save();
        }
    }

    pub fn add_subgoal(&mut self, text: &str) -> Result<String, String> {
        let state = self.require_goal()?;
        let added = state.add_subgoal(text)?;
        self.save();
        Ok(added)
    }

    pub fn remove_subgoal(&mut self, index_1based: usize) -> Result<String, String> {
        let state = self.require_goal()?;
        let removed = state.remove_subgoal(index_1based)?;
        self.save();
        Ok(removed)
    }

    pub fn clear_subgoals(&mut self) -> Result<usize, String> {
        let state = self.require_goal()?;
        let count = state.clear_subgoals();
        self.save();
        Ok(count)
    }

    pub fn render_subgoals(&self) -> String {
        let Some(state) = &self.state else {
            return "(no active goal)".to_owned();
        };
        let block = state.render_subgoals_block();
        if block.is_empty() {
            "(no subgoals — use /goal add <criterion> to add criteria)".to_owned()
        } else {
            block
        }
    }

    pub fn add_gate(
        &mut self,
        command: &str,
        timeout_seconds: Option<u64>,
        max_retries: Option<u32>,
    ) -> Result<GoalGate, String> {
        let state = self.require_goal()?;
        let gate = state.add_gate(command, timeout_seconds, max_retries)?;
        self.save();
        Ok(gate)
    }

    pub fn remove_gate(&mut self, index_1based: usize) -> Result<String, String> {
        let state = self.require_goal()?;
        let removed = state.remove_gate(index_1based)?;
        self.save();
        Ok(removed)
    }

    pub fn clear_gates(&mut self) -> Result<usize, String> {
        let state = self.require_goal()?;
        let count = state.clear_gates();
        self.save();
        Ok(count)
    }

    pub fn render_gates(&self) -> String {
        let Some(state) = &self.state else {
            return "(no active goal)".to_owned();
        };
        if state.gates.is_empty() {
            return "(no quality gates — use /goal gate add <command> to require one)".to_owned();
        }
        state
            .gates
            .iter()
            .enumerate()
            .map(|(index, gate)| {
                let status = match gate.last_exit_code {
                    Some(0) => " ✓ passing".to_owned(),
                    Some(code) => format!(
                        " ✗ failing (exit {code}, attempt {}/{})",
                        gate.attempts, gate.max_retries
                    ),
                    None => String::new(),
                };
                format!("- {}. $ {}{status}", index + 1, gate.command)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn park(
        &mut self,
        reason: &str,
        configure: impl FnOnce(&mut GoalState),
    ) -> Result<GoalState, String> {
        let now = self.clock.now();
        let state = self.require_active()?;
        state.clear_wait();
        configure(state);
        state.waiting_reason = Some(reason.trim().to_owned()).filter(|reason| !reason.is_empty());
        state.waiting_since = now;
        self.save();
        Ok(self.state.clone().expect("parked state"))
    }

    pub fn wait_on(&mut self, pid: u32, reason: &str) -> Result<GoalState, String> {
        if pid == 0 {
            return Err("pid must be a positive integer".to_owned());
        }
        if !self.probes.pid_alive(pid) {
            return Err("pid is not alive on this host".to_owned());
        }
        self.park(reason, |state| state.waiting_on_pid = Some(pid))
    }

    pub fn wait_on_session(&mut self, session_id: &str, reason: &str) -> Result<GoalState, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err("session_id must be a non-empty string".to_owned());
        }
        let session_id = session_id.to_owned();
        self.park(reason, |state| state.waiting_on_session = Some(session_id))
    }

    pub fn wait_for_seconds(
        &mut self,
        seconds: u64,
        reason: &str,
        on_delegations: usize,
    ) -> Result<GoalState, String> {
        if seconds == 0 {
            return Err("seconds must be a positive integer".to_owned());
        }
        let until = self.clock.now() + seconds as f64;
        self.park(reason, |state| {
            state.waiting_until = until;
            state.waiting_on_delegations = on_delegations;
        })
    }

    pub fn stop_waiting(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else {
            return false;
        };
        if state.waiting_on_pid.is_none()
            && state.waiting_on_session.is_none()
            && state.waiting_until == 0.0
        {
            return false;
        }
        state.clear_wait();
        self.save();
        true
    }

    /// True iff a barrier is set and still unsatisfied. Satisfied/aged barriers are lazily
    /// cleared and persisted here, matching upstream's `is_waiting`.
    pub fn is_waiting(&mut self) -> bool {
        let now = self.clock.now();
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        let mut still = if let Some(session) = state.waiting_on_session.as_deref() {
            self.probes.session_waiting(session)
        } else if let Some(pid) = state.waiting_on_pid {
            self.probes.pid_alive(pid)
        } else if state.waiting_until > 0.0 {
            let mut active = now < state.waiting_until;
            if active && state.waiting_on_delegations > 0 {
                let live = self.probes.active_delegations(&self.session_id);
                if live < state.waiting_on_delegations {
                    active = false;
                }
            }
            active
        } else {
            return false;
        };
        if still
            && state.waiting_since > 0.0
            && state.waiting_until == 0.0
            && now - state.waiting_since > MAX_BARRIER_WAIT_S
        {
            still = false;
        }
        if !still {
            self.stop_waiting();
        }
        still
    }

    /// Upstream `goal_blocks_loop_tick`: an active, unparked goal owns the idle boundary and
    /// defers `/loop` ticks (and the heartbeat driver's idle wakeup). Parked/paused/done goals
    /// do not block; a parked goal without a live barrier is lazily cleared.
    pub fn blocks_idle_wakeup(&mut self) -> bool {
        self.is_active() && !self.is_waiting()
    }

    /// Alias with the upstream loop module's name.
    pub fn goal_blocks_loop_tick(&mut self) -> bool {
        self.blocks_idle_wakeup()
    }

    /// Upstream `_maybe_resume_parked_goal`: an active goal with a wait barrier that has lifted
    /// returns its next continuation prompt once (the barrier is lazily cleared by `is_waiting`).
    pub fn take_parked_resume(&mut self) -> Option<String> {
        let state = self.state.as_ref()?;
        if state.status != "active" {
            return None;
        }
        let parked = state.waiting_on_pid.is_some()
            || state.waiting_on_session.is_some()
            || state.waiting_until > 0.0;
        if !parked || self.is_waiting() {
            return None;
        }
        self.next_continuation_prompt()
    }

    fn check_gates(&mut self, runner: &dyn GateRunner) -> Option<(GoalDecision, bool)> {
        let state = self.state.as_ref()?;
        if state.gates.is_empty() {
            return None;
        }
        let goal = state.goal.clone();
        let mut failure: Option<(GoalDecision, bool)> = None;
        for gate in self.state.as_mut()?.gates.iter_mut() {
            let result = runner.run(&gate.command, gate.timeout_seconds);
            gate.last_exit_code = Some(result.exit_code);
            gate.last_output_tail = result.output_tail.clone();
            if result.passed {
                gate.attempts = 0;
                continue;
            }
            gate.attempts += 1;
            let attempts = gate.attempts;
            let max_retries = gate.max_retries;
            let command = gate.command.clone();
            let tail = result.output_tail;
            if attempts > max_retries {
                let reason = format!(
                    "quality gate exhausted {} retries: $ {command}",
                    max_retries
                );
                let paused_reason = format!(
                    "quality gate exhausted {} retries: $ {command}",
                    max_retries
                );
                let decision = self.pause_decision(
                    &paused_reason,
                    "gate_failed",
                    &reason,
                    &format!(
                        "⏸ Goal paused — quality gate still failing after {max_retries} retries: $ {command} (exit {}). Fix it manually or /goal gate remove it, then /goal resume.",
                        result.exit_code
                    ),
                );
                failure = Some((decision, true));
            } else {
                self.save();
                let prompt = CONTINUATION_PROMPT_GATE_FAILED_TEMPLATE
                    .replace("{goal}", &goal)
                    .replace("{command}", &command)
                    .replace("{exit_code}", &result.exit_code.to_string())
                    .replace("{attempt}", &attempts.to_string())
                    .replace("{max_retries}", &max_retries.to_string())
                    .replace(
                        "{output}",
                        if tail.trim().is_empty() {
                            "(no output)"
                        } else {
                            &tail
                        },
                    );
                let state = self.state.as_ref().expect("active");
                let message = format!(
                    "✗ Quality gate failed ({}/{} turns, attempt {attempts}/{max_retries}): $ {command}",
                    state.turns_used, state.max_turns
                );
                failure = Some((
                    GoalDecision::new(
                        Some("active"),
                        true,
                        Some(prompt),
                        "gate_failed",
                        &format!("gate failed (exit {}): $ {command}", result.exit_code),
                        &message,
                    ),
                    false,
                ));
            }
            break;
        }
        if failure.is_none() {
            self.save();
        }
        failure
    }

    fn pause_decision(
        &mut self,
        paused_reason: &str,
        verdict: &str,
        reason: &str,
        message: &str,
    ) -> GoalDecision {
        if let Some(state) = self.state.as_mut() {
            state.status = "paused".to_owned();
            state.paused_reason = Some(paused_reason.to_owned());
            state.last_verdict = Some(verdict.to_owned());
            state.last_reason = Some(reason.to_owned());
        }
        self.save();
        GoalDecision::new(Some("paused"), false, None, verdict, reason, message)
    }

    fn waiting_decision(&self, state: &GoalState) -> GoalDecision {
        let target = if let Some(session) = &state.waiting_on_session {
            format!("session {session}")
        } else if let Some(pid) = state.waiting_on_pid {
            format!("pid {pid}")
        } else {
            format!(
                "{}s remaining",
                (state.waiting_until - self.clock.now()).max(0.0) as i64
            )
        };
        let reason = state
            .waiting_reason
            .clone()
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(|| target.clone());
        GoalDecision::new(
            Some("active"),
            false,
            None,
            "waiting",
            &reason,
            &format!("⏳ Goal parked — waiting on {target}: {reason}"),
        )
    }

    fn apply_wait_directive(
        &mut self,
        directive: &WaitDirective,
        reason: &str,
        active_delegations: usize,
    ) -> Option<GoalDecision> {
        let target = match directive {
            WaitDirective::Session(session) => {
                let parked = self.wait_on_session(session, reason).ok()?;
                format!("session {}", parked.waiting_on_session.unwrap_or_default())
            }
            WaitDirective::Pid(pid) => match self.wait_on(*pid, reason) {
                Ok(parked) => format!("pid {}", parked.waiting_on_pid.unwrap_or_default()),
                Err(_) => return None,
            },
            WaitDirective::Seconds(seconds) => {
                self.wait_for_seconds(*seconds, reason, active_delegations)
                    .ok()?;
                format!("{seconds}s")
            }
        };
        Some(GoalDecision::new(
            Some("active"),
            false,
            None,
            "wait",
            reason,
            &format!("⏳ Goal parked (judge) — waiting on {target}: {reason}"),
        ))
    }

    fn budget_pause(&mut self, verdict: &str, reason: &str, note: &str) -> GoalDecision {
        let (turns, max_turns) = self
            .state
            .as_ref()
            .map(|state| (state.turns_used, state.max_turns))
            .unwrap_or((0, default_max_turns()));
        let paused_reason = format!("turn budget exhausted ({turns}/{max_turns})");
        let message = format!(
            "⏸ Goal paused — {turns}/{max_turns} turns used{note}. Use /goal resume to keep going, or /goal clear to stop."
        );
        self.pause_decision(&paused_reason, verdict, reason, &message)
    }

    /// Snapshot everything a judge call needs without holding a borrow across an async call.
    fn begin_evaluation(
        &mut self,
        gates: &dyn GateRunner,
        last_response: &str,
        background: &[BackgroundProcess],
        active_delegations: usize,
    ) -> EvalBoundary {
        let Some(state_snapshot) = self.state.clone() else {
            return EvalBoundary::Decision(GoalDecision::new(
                None,
                false,
                None,
                "inactive",
                "no active goal",
                "",
            ));
        };
        if state_snapshot.status != "active" {
            return EvalBoundary::Decision(GoalDecision::new(
                Some(&state_snapshot.status),
                false,
                None,
                "inactive",
                "no active goal",
                "",
            ));
        }
        if self.is_waiting() {
            let state = self.state.as_ref().expect("active after is_waiting");
            return EvalBoundary::Decision(self.waiting_decision(state));
        }
        let now = self.clock.now();
        {
            let state = self.state.as_mut().expect("active state");
            state.turns_used = state.turns_used.saturating_add(1);
            state.last_turn_at = now;
        }

        // Gates run before the judge: deterministic failure evidence short-circuits judging.
        if let Some((mut decision, paused)) = self.check_gates(gates) {
            if !paused {
                let (turns_used, max_turns) = {
                    let state = self.state.as_ref().expect("active state");
                    (state.turns_used, state.max_turns)
                };
                if turns_used >= max_turns {
                    return EvalBoundary::Decision(self.budget_pause(
                        "gate_failed",
                        &decision.reason,
                        " (a quality gate is still failing)",
                    ));
                }
                decision.status = Some("active".to_owned());
            }
            return EvalBoundary::Decision(decision);
        }

        let snapshot = self.state.as_ref().expect("active state");
        if snapshot.goal.trim().is_empty() {
            return EvalBoundary::Skipped {
                verdict: GoalVerdict::Skipped,
                reason: "empty goal".to_owned(),
            };
        }
        if last_response.trim().is_empty() {
            return EvalBoundary::Skipped {
                verdict: GoalVerdict::Continue,
                reason: "empty response (nothing to evaluate)".to_owned(),
            };
        }
        let prompt = JudgePrompt {
            goal: snapshot.goal.clone(),
            last_response: last_response.to_owned(),
            subgoals: snapshot.subgoals.clone(),
            contract: snapshot.has_contract().then(|| snapshot.contract.clone()),
            background: background.to_vec(),
            active_delegations,
            now,
            user_prompt: String::new(),
        };
        let user_prompt = prompt.request().user_prompt();
        EvalBoundary::Judge(JudgePrompt {
            user_prompt,
            ..prompt
        })
    }

    fn judge_result(
        raw: Result<String, JudgeError>,
    ) -> (GoalVerdict, String, bool, Option<WaitDirective>, bool) {
        match raw {
            Ok(raw) => {
                let parsed = parse_judge_response(&raw);
                (
                    parsed.verdict,
                    parsed.reason,
                    parsed.parse_failed,
                    parsed.wait_directive,
                    false,
                )
            }
            Err(error) => (
                GoalVerdict::Continue,
                format!("judge error: {}", error.message),
                false,
                None,
                error.transport,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_evaluation(
        &mut self,
        verdict: GoalVerdict,
        reason: String,
        parse_failed: bool,
        wait_directive: Option<WaitDirective>,
        transport_failed: bool,
        active_delegations: usize,
    ) -> GoalDecision {
        {
            let state = self.state.as_mut().expect("active state");
            state.last_verdict = Some(verdict.as_str().to_owned());
            state.last_reason = Some(reason.clone());
            state.consecutive_parse_failures = if parse_failed {
                state.consecutive_parse_failures.saturating_add(1)
            } else {
                0
            };
            state.consecutive_transport_failures = if transport_failed {
                state.consecutive_transport_failures.saturating_add(1)
            } else {
                0
            };
        }

        if verdict == GoalVerdict::Wait
            && let Some(directive) = wait_directive
            && let Some(parked) = self.apply_wait_directive(&directive, &reason, active_delegations)
        {
            return parked;
        }

        if verdict == GoalVerdict::Blocked {
            let paused_reason = format!("judged unachievable: {reason}");
            return self.pause_decision(
                &paused_reason,
                "blocked",
                &reason,
                &format!(
                    "🚫 Goal judged unachievable — paused: {reason} Re-scope with /goal set, or override with /goal resume."
                ),
            );
        }

        if verdict == GoalVerdict::Done {
            if let Some(state) = self.state.as_mut() {
                state.status = "done".to_owned();
                state.last_verdict = Some("done".to_owned());
                state.last_reason = Some(reason.clone());
            }
            self.save();
            return GoalDecision::new(
                Some("done"),
                false,
                None,
                "done",
                &reason,
                &format!("✓ Goal achieved: {reason}"),
            );
        }

        let (parse_failures, transport_failures) = {
            let state = self.state.as_ref().expect("active state");
            (
                state.consecutive_parse_failures,
                state.consecutive_transport_failures,
            )
        };
        if transport_failures >= DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES {
            let paused_reason = format!(
                "judge API unreachable {transport_failures} turns in a row (check auxiliary.goal_judge provider/key in config.yaml)"
            );
            let message = format!(
                "⏸ Goal paused — judge API returned errors ({transport_failures} turns). Check the goal_judge provider/key in ~/.hermes/config.yaml:\n  auxiliary:\n    goal_judge:\n      provider: deepseek\n      model: deepseek-flash\nThen /goal resume to continue."
            );
            return self.pause_decision(&paused_reason, "continue", &reason, &message);
        }
        if parse_failures >= DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES {
            let paused_reason =
                format!("judge model returned unparseable output {parse_failures} turns in a row");
            let message = format!(
                "⏸ Goal paused — the judge model ({parse_failures} turns) isn't returning the required JSON verdict. Route the judge to a stricter model in ~/.hermes/config.yaml:\n  auxiliary:\n    goal_judge:\n      provider: openrouter\n      model: google/gemini-3-flash-preview\nThen /goal resume to continue."
            );
            return self.pause_decision(&paused_reason, "continue", &reason, &message);
        }

        let (turns_used, max_turns) = {
            let state = self.state.as_ref().expect("active state");
            (state.turns_used, state.max_turns)
        };
        if turns_used >= max_turns {
            return self.budget_pause("continue", &reason, "");
        }

        let prompt = self.next_continuation_prompt();
        self.save();
        GoalDecision::new(
            Some("active"),
            true,
            prompt,
            "continue",
            &reason,
            &format!("↻ Continuing toward goal ({turns_used}/{max_turns}): {reason}"),
        )
    }

    /// Run quality gates + judge and update persisted state. Mirrors upstream
    /// `GoalManager.evaluate_after_turn`; both user turns and continuations consume budget.
    pub fn evaluate_after_turn(
        &mut self,
        judge: &dyn GoalJudge,
        gates: &dyn GateRunner,
        last_response: &str,
        background: &[BackgroundProcess],
        active_delegations: usize,
    ) -> GoalDecision {
        match self.begin_evaluation(gates, last_response, background, active_delegations) {
            EvalBoundary::Decision(decision) => decision,
            EvalBoundary::Skipped { verdict, reason } => {
                self.finish_evaluation(verdict, reason, false, None, false, active_delegations)
            }
            EvalBoundary::Judge(prompt) => {
                let request = prompt.request();
                let raw = judge.judge(&request);
                let (verdict, reason, parse_failed, wait_directive, transport_failed) =
                    Self::judge_result(raw);
                self.finish_evaluation(
                    verdict,
                    reason,
                    parse_failed,
                    wait_directive,
                    transport_failed,
                    active_delegations,
                )
            }
        }
    }

    /// Async variant used by CLI/RPC hosts with a production auxiliary client.
    pub async fn evaluate_after_turn_async(
        &mut self,
        judge: &dyn AsyncGoalJudge,
        gates: &dyn GateRunner,
        last_response: &str,
        background: &[BackgroundProcess],
        active_delegations: usize,
    ) -> GoalDecision {
        match self.begin_evaluation(gates, last_response, background, active_delegations) {
            EvalBoundary::Decision(decision) => decision,
            EvalBoundary::Skipped { verdict, reason } => {
                self.finish_evaluation(verdict, reason, false, None, false, active_delegations)
            }
            EvalBoundary::Judge(prompt) => {
                let raw = judge
                    .judge_prompt(JUDGE_SYSTEM_PROMPT, &prompt.user_prompt)
                    .await;
                let (verdict, reason, parse_failed, wait_directive, transport_failed) =
                    Self::judge_result(raw);
                self.finish_evaluation(
                    verdict,
                    reason,
                    parse_failed,
                    wait_directive,
                    transport_failed,
                    active_delegations,
                )
            }
        }
    }

    pub fn next_continuation_prompt(&self) -> Option<String> {
        let state = self.state.as_ref()?;
        if state.status != "active" {
            return None;
        }
        if state.has_contract() {
            let mut contract_block = state.contract.render_block();
            if !state.subgoals.is_empty() {
                contract_block.push('\n');
                for (index, text) in state.subgoals.iter().enumerate() {
                    contract_block.push_str(&format!("- Extra criterion {}: {text}\n", index + 1));
                }
                contract_block = contract_block.trim_end().to_owned();
            }
            return Some(
                CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE
                    .replace("{goal}", &state.goal)
                    .replace("{contract_block}", &contract_block),
            );
        }
        if !state.subgoals.is_empty() {
            return Some(
                CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE
                    .replace("{goal}", &state.goal)
                    .replace("{subgoals_block}", &state.render_subgoals_block()),
            );
        }
        Some(CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", &state.goal))
    }

    pub fn render_contract(&self) -> String {
        let Some(state) = &self.state else {
            return "(no active goal)".to_owned();
        };
        if state.has_contract() {
            state.contract.render_block()
        } else {
            "(no completion contract — set one with /goal draft <objective> or inline field: value lines)"
                .to_owned()
        }
    }

    /// Carry a goal across compression session rotation (copy to child, archive parent).
    pub fn migrate_to(&mut self, new_session_id: &str) -> bool {
        if new_session_id.trim().is_empty() || new_session_id == self.session_id {
            return false;
        }
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        if state.status == "cleared" || load_goal(&*self.store, new_session_id).is_some() {
            return false;
        }
        let new_key = meta_key(new_session_id);
        if self.store.set(&new_key, &state.to_json()).is_err() {
            return false;
        }
        if let Some(parent) = self.state.as_mut() {
            parent.status = "cleared".to_owned();
        }
        self.save();
        true
    }
}

pub fn meta_key(session_id: &str) -> String {
    format!("goal:{session_id}")
}

pub fn load_goal(store: &dyn StateMetaStore, session_id: &str) -> Option<GoalState> {
    if session_id.is_empty() {
        return None;
    }
    let raw = store.get(&meta_key(session_id)).ok()??;
    GoalState::from_json(&raw).ok()
}

pub fn save_goal(store: &dyn StateMetaStore, session_id: &str, state: &GoalState) -> bool {
    !session_id.is_empty() && store.set(&meta_key(session_id), &state.to_json()).is_ok()
}

pub fn clear_goal(store: &dyn StateMetaStore, session_id: &str) {
    if let Some(mut state) = load_goal(store, session_id) {
        state.status = "cleared".to_owned();
        let _ = store.set(&meta_key(session_id), &state.to_json());
    }
}

pub fn migrate_goal_to_session(
    store: &dyn StateMetaStore,
    old_session_id: &str,
    new_session_id: &str,
) -> bool {
    if old_session_id.is_empty() || new_session_id.is_empty() || old_session_id == new_session_id {
        return false;
    }
    let Some(mut state) = load_goal(store, old_session_id) else {
        return false;
    };
    if state.status == "cleared" || load_goal(store, new_session_id).is_some() {
        return false;
    }
    if !save_goal(store, new_session_id, &state) {
        return false;
    }
    state.status = "cleared".to_owned();
    let _ = save_goal(store, old_session_id, &state);
    true
}

/// Goal kick prompt: avoid re-sending a pasted handoff that is substantially the whole user
/// message; otherwise the goal text itself.
pub fn goal_kick_prompt(goal: &str, last_user_message: &str) -> String {
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let goal_norm = normalize(goal);
    let last_norm = normalize(last_user_message);
    if goal_norm.chars().count() >= GOAL_REPASTE_MIN_CHARS
        && last_norm.contains(&goal_norm)
        && goal_norm.chars().count() as f64
            >= GOAL_REPASTE_MIN_SHARE * last_norm.chars().count() as f64
    {
        return GOAL_ALREADY_SEEN_KICK.to_owned();
    }
    goal.to_owned()
}

fn status_meta(state: &GoalState) -> String {
    let mut parts = vec![format!("{}/{} turns", state.turns_used, state.max_turns)];
    if !state.subgoals.is_empty() {
        parts.push(format!(
            "{} subgoal{}",
            state.subgoals.len(),
            if state.subgoals.len() == 1 { "" } else { "s" }
        ));
    }
    if state.has_contract() {
        parts.push("contract".to_owned());
    }
    if !state.gates.is_empty() {
        parts.push(format!(
            "{} gate{}",
            state.gates.len(),
            if state.gates.len() == 1 { "" } else { "s" }
        ));
    }
    parts.join(", ")
}

fn formatter_wait_reason(state: &GoalState, target: String) -> String {
    state
        .waiting_reason
        .clone()
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or(target)
}

// ── Auto-continuation driver ───────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct GoalLoopOutcome {
    pub final_response: String,
    pub turns_run: usize,
    pub decisions: Vec<GoalDecision>,
    pub status: Option<String>,
}

/// Drive the goal continuation controller through real runtime turns using an injected judge,
/// gate runner, clock and model. Bounded by `max_continuations`; the goal's own turn budget is
/// enforced by [`GoalManager::evaluate_after_turn`].
#[allow(clippy::too_many_arguments)]
#[allow(unused_assignments)]
pub async fn run_goal_auto_continuation<S, M, T>(
    session: &mut S,
    model: &mut M,
    tools: &T,
    manager: &mut GoalManager,
    judge: &dyn GoalJudge,
    gates: &dyn GateRunner,
    input: TurnInput,
    events: mpsc::Sender<crate::TurnEvent>,
    cancel: CancellationToken,
    max_continuations: usize,
    mut make_limits: impl FnMut() -> TurnLimits,
    background: &[BackgroundProcess],
) -> Result<GoalLoopOutcome, TurnError>
where
    S: Session + ?Sized,
    M: Model + ?Sized,
    T: ToolDispatcher + ?Sized,
{
    let mut next_input = input;
    let mut turns_run = 0usize;
    let mut decisions = Vec::new();
    let mut final_response = String::new();
    let max_turns = max_continuations.max(1);
    loop {
        let result = run_turn(
            session,
            model,
            tools,
            next_input,
            events.clone(),
            cancel.clone(),
            make_limits(),
        )
        .await;
        let committed = match result {
            Ok(committed) => committed,
            Err(TurnError::Cancelled) => {
                if manager.is_active() {
                    manager.pause("user-interrupted (Ctrl+C)");
                }
                return Err(TurnError::Cancelled);
            }
            Err(error) => return Err(error),
        };
        turns_run += 1;
        final_response = committed.response;
        if final_response.trim().is_empty() {
            break;
        }
        let decision = manager.evaluate_after_turn(judge, gates, &final_response, background, 0);
        let should_continue = decision.should_continue;
        let prompt = decision.continuation_prompt.clone();
        decisions.push(decision);
        if !should_continue {
            break;
        }
        let Some(prompt) = prompt else {
            break;
        };
        if turns_run >= max_turns {
            break;
        }
        next_input = TurnInput::New(prompt);
    }
    Ok(GoalLoopOutcome {
        final_response,
        turns_run,
        decisions,
        status: manager.state().map(|state| state.status.clone()),
    })
}
