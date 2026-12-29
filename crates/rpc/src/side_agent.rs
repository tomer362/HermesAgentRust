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
