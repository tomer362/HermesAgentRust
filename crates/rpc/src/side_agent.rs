//! Bounded side agents behind `prompt.btw` and `prompt.background`.
//!
//! Upstream forks the live Python agent for `/btw` and runs a fresh one for
//! `prompt.background`; this port routes both through one injectable
//! [`SideAgentRunner`] seam. The default runner is a profile-scoped auxiliary
//! one-shot call (`AuxiliaryTaskClient`), so tests/hosts can substitute a
//! deterministic runner without network access.

use std::path::PathBuf;

use async_trait::async_trait;
use hermes_contracts::Message;
use hermes_providers::auxiliary_client::AuxiliaryTaskClient;

pub(crate) const SIDE_QUESTION_TASK: &str = "side_question";
pub(crate) const BACKGROUND_TASK: &str = "background";

pub(crate) const ONESHOT_INSTRUCTIONS: &str = "You are the same AI assistant that is currently working inside the conversation transcribed below. The user has asked a quick SIDE question with /btw while the main work continues.\nRules:\n- Answer ONLY the side question. Do not continue, redo, or critique the main task.\n- Use the transcript as your primary context; it is a snapshot and may not include the very latest activity.\n- If the transcript does not contain enough information to answer, say so plainly instead of guessing.\n- Be concise and direct.";

const PER_MESSAGE_CHAR_CAP: usize = 2000;
const TRANSCRIPT_CHAR_BUDGET: usize = 24000;

#[async_trait]
pub trait SideAgentRunner: Send + Sync {
    async fn run(
        &self,
        task: &str,
        session_id: &str,
        system_prompt: Option<&str>,
        user_prompt: &str,
    ) -> Result<String, String>;
}

/// Default runner: one profile-scoped auxiliary task call (main route fallback).
pub(crate) struct AuxiliarySideAgent {
    profile_root: PathBuf,
}

impl AuxiliarySideAgent {
    pub(crate) fn new(profile_root: PathBuf) -> Self {
        Self { profile_root }
    }
}

#[async_trait]
impl SideAgentRunner for AuxiliarySideAgent {
    async fn run(
        &self,
        task: &str,
        session_id: &str,
        system_prompt: Option<&str>,
        user_prompt: &str,
    ) -> Result<String, String> {
        AuxiliaryTaskClient::new(self.profile_root.clone(), Some(session_id.to_owned()), task)
            .complete(system_prompt, user_prompt)
            .await
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Plain-text transcript for the fallback `/btw` path: newest-biased fit to a
/// 24k character budget, tool results truncated, tool calls summarized by name.
pub(crate) fn render_history_for_side_question(messages: &[Message]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for message in messages {
        match message {
            Message::User { content } => {
                if !content.is_empty() {
                    lines.push(format!(
                        "USER: {}",
                        truncate_chars(content, PER_MESSAGE_CHAR_CAP)
                    ));
                }
            }
            Message::Assistant { content, .. } => {
                if !content.is_empty() {
                    lines.push(format!(
                        "ASSISTANT: {}",
                        truncate_chars(content, PER_MESSAGE_CHAR_CAP)
                    ));
                }
            }
            Message::AssistantToolCalls { calls, content, .. } => {
                let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
                lines.push(format!("ASSISTANT [called tools: {}]", names.join(", ")));
                if let Some(content) = content.as_deref().filter(|text| !text.is_empty()) {
                    lines.push(format!(
                        "ASSISTANT: {}",
                        truncate_chars(content, PER_MESSAGE_CHAR_CAP)
                    ));
                }
            }
            Message::Tool { content, .. } => {
                if !content.is_empty() {
                    lines.push(format!(
                        "TOOL RESULT: {}",
                        truncate_chars(content, PER_MESSAGE_CHAR_CAP)
                    ));
                }
            }
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0_usize;
    for line in lines.iter().rev() {
        let cost = line.chars().count() + 1;
        if used + cost > TRANSCRIPT_CHAR_BUDGET && !kept.is_empty() {
            break;
        }
        kept.push(line.clone());
        used += cost;
    }
    if kept.is_empty() {
        return "(no prior conversation)".to_owned();
    }
    let prefix = if kept.len() < lines.len() {
        "[...older conversation omitted...]\n"
    } else {
        ""
    };
    kept.reverse();
    format!("{prefix}{}", kept.join("\n"))
}

pub(crate) fn side_question_user_prompt(messages: &[Message], question: &str) -> String {
    format!(
        "Conversation transcript (snapshot):\n-----\n{}\n-----\n\nSide question: {question}",
        render_history_for_side_question(messages)
    )
}

pub(crate) fn side_task_id(prefix: &str) -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", random.chars().take(6).collect::<String>())
}

const COMMIT_INSTRUCTIONS: &str = "You write git commit messages. Given a diff of staged changes, write ONE concise Conventional Commits message describing what the change does and why.\nRules:\n- Subject line: type(scope): summary — imperative mood, lower-case, no trailing period, ≤ 72 characters. Types: feat, fix, refactor, perf, docs, test, build, chore, style, ci.\n- Omit the scope if it isn't obvious.\n- Add a short body (wrapped at ~72 cols) ONLY when the change needs explanation; skip it for small/obvious changes.\n- Describe the actual change, never restate the diff line-by-line.\n- Return ONLY the commit message text — no quotes, no markdown fences, no preamble.";

fn truncate_prompt(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push_str("\n…(truncated)");
    out
}

fn commit_message_template(
    variables: &serde_json::Map<String, serde_json::Value>,
) -> (String, String) {
    let text = |key: &str| {
        variables
            .get(key)
            .map(|value| match value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    let diff = truncate_prompt(&text("diff"), 12_000);
    let recent = truncate_prompt(&text("recent_commits"), 1_500);
    let mut parts: Vec<String> = Vec::new();
    if !recent.trim().is_empty() {
        parts.push(format!(
            "Recent commit subjects from this repo (match their style/conventions):\n{recent}"
        ));
    }
    parts.push(format!(
        "Diff to describe:\n{}",
        if diff.is_empty() {
            "(no textual diff available)"
        } else {
            &diff
        }
    ));
    let avoid = truncate_prompt(text("avoid").trim(), 1_000);
    if !avoid.is_empty() {
        parts.push(format!(
            "You already proposed the message below and the user wants a different one. Write a NEW message with different wording (and, if reasonable, a different emphasis or scope framing) — do not repeat it:\n{avoid}"
        ));
    }
    (COMMIT_INSTRUCTIONS.to_owned(), parts.join("\n\n"))
}

fn strip_code_fence(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_owned();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() >= 2 && lines.last().is_some_and(|line| line.trim() == "```") {
        return lines[1..lines.len() - 1].join("\n").trim().to_owned();
    }
    trimmed.to_owned()
}

/// Stateless one-shot completion behind `llm.oneshot` (templates + explicit prompts).
pub(crate) async fn llm_oneshot(
    profile_root: std::path::PathBuf,
    injected: Option<std::sync::Arc<dyn SideAgentRunner>>,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Value, crate::protocol::RpcError> {
    use serde_json::Value;
    let template = params
        .get("template")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|template| !template.is_empty());
    let mut instructions = params
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut user_input = params
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if template.is_none() && instructions.trim().is_empty() && user_input.trim().is_empty() {
        return Err(crate::protocol::RpcError::new(
            4030,
            "llm.oneshot requires a template or instructions/input",
        ));
    }
    if let Some(template) = template {
        let variables = params
            .get("variables")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        match template {
            "commit_message" => {
                let (system, user) = commit_message_template(&variables);
                instructions = system;
                user_input = user;
            }
            other => {
                return Err(crate::protocol::RpcError::new(
                    4031,
                    format!("unknown one-shot template: {other}"),
                ));
            }
        }
    }
    if instructions.trim().is_empty() && user_input.trim().is_empty() {
        return Err(crate::protocol::RpcError::new(
            4032,
            "run_oneshot requires a template or instructions/user_input",
        ));
    }
    let task = params
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task| !task.is_empty())
        .unwrap_or("title_generation")
        .to_owned();
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let runner: std::sync::Arc<dyn SideAgentRunner> = match injected {
        Some(runner) => runner,
        None => std::sync::Arc::new(AuxiliarySideAgent::new(profile_root)),
    };
    let system = (!instructions.trim().is_empty()).then_some(instructions.as_str());
    let text = runner
        .run(&task, &session_id, system, &user_input)
        .await
        .map_err(|error| {
            crate::protocol::RpcError::new(5030, format!("one-shot generation failed: {error}"))
        })?;
    Ok(serde_json::json!({"text": strip_code_fence(&text)}))
}
