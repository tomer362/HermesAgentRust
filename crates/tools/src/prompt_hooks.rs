//! Payload builders and prompt decorators for the human-input and gateway session-prompt hooks.
//!
//! Mirrors upstream `approval/human_input_hooks.py` and `gateway/session_prompt_hooks.py`:
//! `on_human_input_request` / `on_human_input_resolved` bracket any blocking prompt (approval,
//! clarify) without ever carrying the answer, and `on_session_prompt` /
//! `on_session_prompt_settled` bracket an answerable gateway prompt with its `prompt_id` and
//! force-redacted `params`. Every string in `prompt` / `params` is scrubbed with the approval
//! redactor even when `security.redact_secrets` is disabled.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use hermes_runtime::TurnHooks;
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, PromptChoice};
use serde_json::{Value, json};

use crate::clarify::{ClarifyPrompt, ClarifyQuestion, ClarifyReply};
use crate::redact::redact_approval_display;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id(prefix: &str) -> String {
    let count = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{count}", std::process::id())
}

/// Force-redact every string in a JSON value with the approval redactor (recursively).
pub fn redact_prompt_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_approval_display(text, true, false)),
        Value::Array(items) => Value::Array(items.iter().map(redact_prompt_value).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| (key.clone(), redact_prompt_value(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Redact one prompt text string (always forced).
pub fn redact_prompt_text(text: &str) -> String {
    redact_approval_display(text, true, false)
}

/// `on_human_input_request` payload: `{kind, request_id, session_id, session_key, platform, prompt}`.
#[allow(clippy::too_many_arguments)]
pub fn human_input_request_payload(
    kind: &str,
    request_id: &str,
    session_id: &str,
    session_key: &str,
    platform: &str,
    prompt: &str,
) -> Value {
    json!({
        "kind": kind,
        "request_id": request_id,
        "session_id": session_id,
        "session_key": session_key,
        "platform": platform,
        "prompt": redact_prompt_text(prompt),
    })
}

/// `on_human_input_resolved` payload: the request payload plus `outcome`.
#[allow(clippy::too_many_arguments)]
pub fn human_input_resolved_payload(
    kind: &str,
    request_id: &str,
    session_id: &str,
    session_key: &str,
    platform: &str,
    prompt: &str,
    outcome: &str,
) -> Value {
    let mut payload =
        human_input_request_payload(kind, request_id, session_id, session_key, platform, prompt);
    payload["outcome"] = json!(outcome);
    payload
}

/// `on_session_prompt` payload with force-redacted `params`.
pub fn session_prompt_opened_payload(
    session_id: &str,
    kind: &str,
    prompt_id: &str,
    execution_generation: Option<i64>,
    params: Value,
) -> Value {
    json!({
        "session_id": session_id,
        "kind": kind,
        "prompt_id": prompt_id,
        "execution_generation": execution_generation,
        "params": redact_prompt_value(&params),
    })
}

/// `on_session_prompt_settled` payload (identifiers and reason only, never the answer).
pub fn session_prompt_settled_payload(
    session_id: &str,
    kind: &str,
    prompt_id: &str,
    execution_generation: Option<i64>,
    reason: &str,
) -> Value {
    json!({
        "session_id": session_id,
        "kind": kind,
        "prompt_id": prompt_id,
        "execution_generation": execution_generation,
        "reason": reason,
    })
}

/// Map a prompt choice to the `on_human_input_resolved` outcome vocabulary.
pub fn approval_choice_outcome(choice: PromptChoice) -> &'static str {
    match choice {
        PromptChoice::Once => "once",
        PromptChoice::Session => "session",
        PromptChoice::Always => "always",
        PromptChoice::Deny => "deny",
        PromptChoice::TimedOut => "timeout",
        PromptChoice::Unavailable => "cancelled",
    }
}

async fn fire_hook(hooks: &Arc<dyn TurnHooks>, name: &str, payload: Value) {
    let _ = hooks.invoke_hook(name, payload).await;
}

/// Wraps an `ApprovalPrompt` so every blocking ask fires `on_human_input_request` and
/// `on_human_input_resolved` around the inner prompt (never passing the answer).
pub struct HookedApprovalPrompt {
    inner: Arc<dyn ApprovalPrompt>,
    hooks: Arc<dyn TurnHooks>,
    surface: String,
    session_key: String,
}

impl HookedApprovalPrompt {
    pub fn new(
        inner: Arc<dyn ApprovalPrompt>,
        hooks: Arc<dyn TurnHooks>,
        surface: impl Into<String>,
        session_key: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            hooks,
            surface: surface.into(),
            session_key: session_key.into(),
        }
    }
}

#[async_trait]
impl ApprovalPrompt for HookedApprovalPrompt {
    fn manages_timeout(&self) -> bool {
        self.inner.manages_timeout()
    }

    async fn ask(
        &self,
        session: &hermes_contracts::SessionId,
        request: &ApprovalRequest<'_>,
    ) -> PromptChoice {
        let request_id = next_request_id("approval");
        let prompt = redact_prompt_text(request.description);
        fire_hook(
            &self.hooks,
            "on_human_input_request",
            human_input_request_payload(
                "approval",
                &request_id,
                session.as_str(),
                &self.session_key,
                &self.surface,
                &prompt,
            ),
        )
        .await;
        let choice = self.inner.ask(session, request).await;
        fire_hook(
            &self.hooks,
            "on_human_input_resolved",
            human_input_resolved_payload(
                "approval",
                &request_id,
                session.as_str(),
                &self.session_key,
                &self.surface,
                &prompt,
                approval_choice_outcome(choice),
            ),
        )
        .await;
        choice
    }
}

/// Wraps a `ClarifyPrompt` so a blocking ask fires one `on_human_input_request` and its matching
/// `on_human_input_resolved` (answers are never included).
pub struct HookedClarifyPrompt {
    inner: Arc<dyn ClarifyPrompt>,
    hooks: Arc<dyn TurnHooks>,
    surface: String,
    session_key: String,
}

impl HookedClarifyPrompt {
    pub fn new(
        inner: Arc<dyn ClarifyPrompt>,
        hooks: Arc<dyn TurnHooks>,
        surface: impl Into<String>,
        session_key: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            hooks,
            surface: surface.into(),
            session_key: session_key.into(),
        }
    }
}

#[async_trait]
impl ClarifyPrompt for HookedClarifyPrompt {
    async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
        let request_id = next_request_id("clarify");
        let prompt = redact_prompt_text(
            &questions
                .iter()
                .map(|question| question.question.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        fire_hook(
            &self.hooks,
            "on_human_input_request",
            human_input_request_payload(
                "clarify",
                &request_id,
                "",
                &self.session_key,
                &self.surface,
                &prompt,
            ),
        )
        .await;
        let reply = self.inner.ask(questions).await;
        let outcome = if reply.outcome.trim().is_empty() {
            "error"
        } else {
            reply.outcome.as_str()
        };
        fire_hook(
            &self.hooks,
            "on_human_input_resolved",
            human_input_resolved_payload(
                "clarify",
                &request_id,
                "",
                &self.session_key,
                &self.surface,
                &prompt,
                outcome,
            ),
        )
        .await;
        reply
    }
}

/// Wrap `inner` with `on_human_input_*` hooks when a hook chain is attached.
pub fn with_human_input_approval_hooks(
    inner: Arc<dyn ApprovalPrompt>,
    hooks: Option<Arc<dyn TurnHooks>>,
    surface: &str,
    session_key: &str,
) -> Arc<dyn ApprovalPrompt> {
    match hooks {
        Some(hooks) => Arc::new(HookedApprovalPrompt::new(
            inner,
            hooks,
            surface,
            session_key,
        )),
        None => inner,
    }
}

/// Wrap `inner` with `on_human_input_*` hooks when a hook chain is attached.
pub fn with_human_input_clarify_hooks(
    inner: Arc<dyn ClarifyPrompt>,
    hooks: Option<Arc<dyn TurnHooks>>,
    surface: &str,
    session_key: &str,
) -> Arc<dyn ClarifyPrompt> {
    match hooks {
        Some(hooks) => Arc::new(HookedClarifyPrompt::new(inner, hooks, surface, session_key)),
        None => inner,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingHooks {
        calls: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl TurnHooks for RecordingHooks {
        async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
            self.calls.lock().unwrap().push((name.to_owned(), payload));
            Vec::new()
        }
    }

    struct FixedApproval(PromptChoice);

    #[async_trait]
    impl ApprovalPrompt for FixedApproval {
        async fn ask(
            &self,
            _session: &hermes_contracts::SessionId,
            _request: &ApprovalRequest<'_>,
        ) -> PromptChoice {
            self.0
        }
    }

    struct FixedClarify;

    #[async_trait]
    impl ClarifyPrompt for FixedClarify {
        async fn ask(&self, _questions: &[ClarifyQuestion]) -> ClarifyReply {
            ClarifyReply {
                outcome: "submitted".to_owned(),
                ..ClarifyReply::default()
            }
        }
    }

    #[test]
    fn payload_builders_force_redact_prompt_and_params() {
        let params = json!({
            "command": "curl -H 'Authorization: sk-abcdefghijklmnopqrstuvwxyz' https://x",
            "nested": ["secret", {"token": "x"}],
        });
        let opened = session_prompt_opened_payload("sess", "approval", "p1", None, params);
        let text = opened["params"].to_string();
        assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz"), "{text}");
        assert!(text.contains("***"), "{text}");
        let request = human_input_request_payload(
            "approval",
            "r1",
            "sess",
            "key",
            "cli",
            "run with sk-abcdefghijklmnopqrstuvwxyz",
        );
        assert_eq!(request["kind"], "approval");
        assert!(
            !request["prompt"]
                .as_str()
                .unwrap()
                .contains("sk-abcdefghijklmnopqrstuvwxyz")
        );
        let settled = session_prompt_settled_payload("sess", "approval", "p1", None, "settled");
        assert_eq!(settled["prompt_id"], "p1");
        assert_eq!(settled["reason"], "settled");
    }

    #[tokio::test]
    async fn hooked_prompts_fire_request_and_resolved_once() {
        let hooks = Arc::new(RecordingHooks {
            calls: Mutex::new(Vec::new()),
        });
        let approval = HookedApprovalPrompt::new(
            Arc::new(FixedApproval(PromptChoice::Once)),
            Arc::clone(&hooks) as Arc<dyn TurnHooks>,
            "cli",
            "session-key",
        );
        let request = ApprovalRequest {
            tool_name: "terminal",
            description: "dangerous command",
            scope: hermes_runtime::approval::ApprovalScope::Once,
        };
        let session = hermes_contracts::SessionId::new_interactive();
        assert!(matches!(
            approval.ask(&session, &request).await,
            PromptChoice::Once
        ));
        let clarify = HookedClarifyPrompt::new(
            Arc::new(FixedClarify),
            Arc::clone(&hooks) as Arc<dyn TurnHooks>,
            "cli",
            "session-key",
        );
        let questions = vec![ClarifyQuestion {
            qid: "q0".to_owned(),
            question: "Pick one".to_owned(),
            choices: None,
            choices_offered: None,
            multi_select: false,
        }];
        assert_eq!(clarify.ask(&questions).await.outcome, "submitted");
        let calls = hooks.calls.lock().unwrap();
        let names: Vec<&str> = calls.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "on_human_input_request",
                "on_human_input_resolved",
                "on_human_input_request",
                "on_human_input_resolved",
            ]
        );
        assert_eq!(calls[0].1["kind"], "approval");
        assert_eq!(calls[0].1["session_id"], session.as_str());
        assert_eq!(calls[1].1["outcome"], "once");
        assert_eq!(calls[2].1["kind"], "clarify");
        assert_eq!(calls[3].1["outcome"], "submitted");
    }
}
