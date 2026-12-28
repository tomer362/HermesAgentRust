//! Production curator review runner backed by the auxiliary `curator` task route.
//!
//! Mirrors the LLM half of upstream `agent/curator.py` (`_run_llm_review`): the review prompt
//! runs as a bounded tool-calling loop with only the read/ledgered skill tools attached
//! (`skills_list`, `skill_view`, `skill_manage`), so every mutation goes through the same
//! background-review guards, liveness checks, read-before-write marks, security scan, usage
//! telemetry and audit ledger as the foreground/background skill manager. The model/provider
//! come from `auxiliary.curator` (legacy `curator.auxiliary` fallback) or the profile's main
//! route, and the full tool-call sequence is returned for classification/reporting.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{Message, ToolCall};
use hermes_providers::auxiliary_client::{
    AuxiliaryChatReply, AuxiliaryChatRequest, AuxiliaryTaskClient,
};
use serde_json::{Value, json};

use crate::curator::{CuratorReviewRequest, CuratorReviewRunner, LlmReviewMeta, ToolCallRecord};
use crate::skill_manage::{ReadMarks, SkillManage, read_key};
use crate::skills_tool::{self, SkillsTool};

/// Hard cap on model calls in one curator review pass (each tool-call round is one call).
pub const MAX_REVIEW_TURNS: usize = 32;
/// Tool results returned to the review model are bounded so one giant skill cannot blow up the
/// context; the full tool call arguments are still retained for classification/reports.
pub const MAX_TOOL_RESULT_CHARS: usize = 64 * 1024;
const SUMMARY_CHARS: usize = 240;

/// Injectable one-call chat seam. Production wraps [`AuxiliaryTaskClient`]; tests supply a
/// deterministic scripted backend without HTTP.
#[async_trait]
pub trait CuratorChatBackend: Send + Sync {
    async fn complete_chat(
        &self,
        request: AuxiliaryChatRequest,
    ) -> Result<AuxiliaryChatReply, String>;
}

#[async_trait]
impl CuratorChatBackend for AuxiliaryTaskClient {
    async fn complete_chat(
        &self,
        request: AuxiliaryChatRequest,
    ) -> Result<AuxiliaryChatReply, String> {
        AuxiliaryTaskClient::complete_chat(self, request).await
    }
}

#[derive(Clone)]
struct RunnerCore {
    backend: Arc<dyn CuratorChatBackend>,
    profile: PathBuf,
    max_turns: usize,
}

/// Production [`CuratorReviewRunner`] backed by `AuxiliaryTaskClient` on the `curator` slot.
#[derive(Clone)]
pub struct AuxiliaryCuratorRunner {
    core: RunnerCore,
}

impl AuxiliaryCuratorRunner {
    /// Build the production runner for `profile` using the `curator` auxiliary task/default route.
    pub fn new(profile: &Path) -> Self {
        let client = AuxiliaryTaskClient::new(profile.to_path_buf(), None, "curator");
        Self::with_backend(profile, Arc::new(client))
    }

    /// Build a runner over an injected chat backend (tests/tooling) with the default turn cap.
    pub fn with_backend(profile: &Path, backend: Arc<dyn CuratorChatBackend>) -> Self {
        Self {
            core: RunnerCore {
                backend,
                profile: profile.to_path_buf(),
                max_turns: MAX_REVIEW_TURNS,
            },
        }
    }

    #[must_use]
    pub fn with_max_turns(mut self, max_turns: usize) -> Self {
        self.core.max_turns = max_turns.max(1);
        self
    }

    /// Async form of the review loop (used by tests and asynchronous callers).
    pub async fn run_review_async(&self, request: &CuratorReviewRequest) -> LlmReviewMeta {
        self.core.run(request).await
    }
}

impl CuratorReviewRunner for AuxiliaryCuratorRunner {
    fn run_review(&self, request: &CuratorReviewRequest) -> LlmReviewMeta {
        let core = self.core.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            let request = request.clone();
            std::thread::Builder::new()
                .name("hermes-curator-review".into())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return LlmReviewMeta::failed("could not start curator review runtime");
                    };
                    runtime.block_on(core.run(&request))
                })
                .ok()
                .and_then(|handle| handle.join().ok())
                .unwrap_or_else(|| LlmReviewMeta::failed("review runner panicked"))
        } else {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return LlmReviewMeta::failed("could not start curator review runtime");
            };
            runtime.block_on(core.run(request))
        }
    }
}

impl RunnerCore {
    async fn run(&self, request: &CuratorReviewRequest) -> LlmReviewMeta {
        let profile = &self.profile;
        let marks: ReadMarks = Arc::new(Mutex::new(HashSet::new()));
        let skill_tools = SkillsTool::new(profile);
        let manage = SkillManage::new(profile).for_background_review(Arc::clone(&marks));
        let tools = vec![
            openai_tool(skills_tool::list_definition()),
            openai_tool(skills_tool::view_definition()),
            openai_tool(manage.definition()),
        ];
        let mut messages = vec![Message::User {
            content: request.prompt.clone(),
        }];
        let mut recorded: Vec<ToolCallRecord> = Vec::new();
        let mut model = String::new();
        let mut provider = String::new();
        let mut final_text = String::new();
        let mut finished = false;

        for turn in 0..self.max_turns {
            let chat_request = AuxiliaryChatRequest {
                messages: messages.clone(),
                system_prompt: None,
                model: None,
                tools: tools.clone(),
                max_tokens: None,
                temperature: None,
                timeout: None,
            };
            let reply = match self.backend.complete_chat(chat_request).await {
                Ok(reply) => reply,
                Err(error) => {
                    let message = format!("error ({error})");
                    return LlmReviewMeta {
                        final_response: final_text,
                        summary: message.clone(),
                        model,
                        provider,
                        tool_calls: recorded,
                        error: Some(error),
                    };
                }
            };
            if !reply.model.trim().is_empty() {
                model = reply.model.clone();
            }
            if !reply.provider.trim().is_empty() {
                provider = reply.provider.clone();
            }
            if reply.tool_calls.is_empty() {
                final_text = reply.text.unwrap_or_default().trim().to_owned();
                finished = true;
                break;
            }
            let calls = normalize_calls(&reply.tool_calls, turn);
            messages.push(Message::AssistantToolCalls {
                calls: calls.clone(),
                content: reply.text.clone().filter(|text| !text.trim().is_empty()),
                reasoning: Vec::new(),
            });
            for call in &calls {
                recorded.push(ToolCallRecord {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                let result =
                    execute_tool(&skill_tools, &manage, &marks, &call.name, &call.arguments);
                messages.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: bound_tool_result(&result),
                    effect_disposition: None,
                });
            }
        }

        if !finished {
            let error = format!("curator review exceeded {} tool-call turns", self.max_turns);
            return LlmReviewMeta {
                final_response: final_text,
                summary: format!("error ({error})"),
                model,
                provider,
                tool_calls: recorded,
                error: Some(error),
            };
        }
        LlmReviewMeta {
            final_response: final_text.clone(),
            summary: summarize(&final_text),
            model,
            provider,
            tool_calls: recorded,
            error: None,
        }
    }
}

fn openai_tool(definition: Value) -> Value {
    let name = definition
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let description = definition
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let parameters = definition
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    })
}

fn normalize_calls(calls: &[ToolCall], turn: usize) -> Vec<ToolCall> {
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            let id = if call.id.trim().is_empty() {
                format!("curator_call_{turn}_{index}")
            } else {
                call.id.clone()
            };
            let arguments = match &call.arguments {
                Value::String(raw) => serde_json::from_str(raw)
                    .ok()
                    .unwrap_or_else(|| json!({"_raw": raw})),
                Value::Null => json!({}),
                other => other.clone(),
            };
            ToolCall {
                id,
                name: call.name.clone(),
                arguments,
            }
        })
        .collect()
}

fn execute_tool(
    skills: &SkillsTool,
    manage: &SkillManage,
    marks: &ReadMarks,
    name: &str,
    arguments: &Value,
) -> String {
    let arguments = arguments.as_object().cloned().unwrap_or_default();
    let arguments = Value::Object(arguments);
    match name {
        skills_tool::LIST_TOOL => skills.list(&arguments),
        skills_tool::VIEW_TOOL => {
            let result = skills.view(&arguments);
            if serde_json::from_str::<Value>(&result)
                .ok()
                .and_then(|payload| payload.get("success").and_then(Value::as_bool))
                == Some(true)
                && let Some(skill_name) = arguments.get("name").and_then(Value::as_str)
            {
                let file_path = arguments.get("file_path").and_then(Value::as_str);
                if let Ok(mut guard) = marks.lock() {
                    guard.insert(read_key(skill_name, file_path));
                }
            }
            result
        }
        crate::skill_manage::TOOL => manage.invoke(&arguments, false),
        other => json!({
            "success": false,
            "error": format!("curator review may only use skills_list, skill_view and skill_manage (got '{other}')"),
        })
        .to_string(),
    }
}

fn bound_tool_result(result: &str) -> String {
    if result.chars().count() <= MAX_TOOL_RESULT_CHARS {
        return result.to_owned();
    }
    let mut clipped: String = result.chars().take(MAX_TOOL_RESULT_CHARS).collect();
    clipped.push_str("\n… [tool result truncated for curator review context]");
    clipped
}

fn summarize(final_text: &str) -> String {
    let text = final_text.trim();
    if text.is_empty() {
        return "no change".to_owned();
    }
    if text.chars().count() > SUMMARY_CHARS {
        format!("{}…", text.chars().take(SUMMARY_CHARS).collect::<String>())
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curator::{CuratorRunOptions, run_curator_review};
    use crate::skill_usage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ScriptedChat {
        replies: Mutex<Vec<Result<AuxiliaryChatReply, String>>>,
        requests: Mutex<Vec<AuxiliaryChatRequest>>,
        calls: AtomicUsize,
    }

    impl ScriptedChat {
        fn new(replies: Vec<Result<AuxiliaryChatReply, String>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies),
                requests: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl CuratorChatBackend for ScriptedChat {
        async fn complete_chat(
            &self,
            request: AuxiliaryChatRequest,
        ) -> Result<AuxiliaryChatReply, String> {
            self.requests.lock().unwrap().push(request);
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() {
                return Err("scripted replies exhausted".to_owned());
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            replies.remove(0)
        }
    }

    fn reply(
        text: Option<&str>,
        calls: Vec<ToolCall>,
        model: &str,
        provider: &str,
    ) -> AuxiliaryChatReply {
        let finish_reason = if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        AuxiliaryChatReply {
            model: model.to_owned(),
            provider: provider.to_owned(),
            text: text.map(str::to_owned),
            tool_calls: calls,
            finish_reason: finish_reason.to_owned(),
            usage: Default::default(),
        }
    }

    fn write_managed(profile: &Path, name: &str, body: &str) {
        let dir = profile.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Use when testing {name}.\n---\n# {name}\n{body}\n"
            ),
        )
        .unwrap();
        assert!(skill_usage::mark_agent_created(profile, name));
    }

    fn profile_with_skills() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.yaml"),
            "curator:\n  enabled: true\n  consolidate: true\n",
        )
        .unwrap();
        write_managed(temp.path(), "alpha", "Alpha body.");
        write_managed(temp.path(), "beta", "Beta body.");
        temp
    }

    #[tokio::test]
    async fn tool_loop_marks_views_and_writes_through_background_guards() {
        let temp = profile_with_skills();
        let profile = temp.path();
        let backend = ScriptedChat::new(vec![
            Ok(reply(
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "skill_view".into(),
                    arguments: json!({"name": "alpha"}),
                }],
                "curator-model",
                "curator-provider",
            )),
            Ok(reply(
                None,
                vec![ToolCall {
                    id: "c2".into(),
                    name: "skill_manage".into(),
                    arguments: json!({
                        "action": "patch",
                        "name": "alpha",
                        "old_string": "Alpha body.",
                        "new_string": "Alpha body, improved."
                    }),
                }],
                "curator-model",
                "curator-provider",
            )),
            Ok(reply(
                None,
                vec![ToolCall {
                    id: "c3".into(),
                    name: "skill_manage".into(),
                    arguments: json!({
                        "action": "create",
                        "name": "umbrella",
                        "content": "---\nname: umbrella\ndescription: Umbrella.\n---\n# Umbrella\n"
                    }),
                }],
                "curator-model",
                "curator-provider",
            )),
            Ok(reply(
                None,
                vec![ToolCall {
                    id: "c4".into(),
                    name: "skill_manage".into(),
                    arguments: json!({
                        "action": "delete",
                        "name": "beta",
                        "absorbed_into": "umbrella"
                    }),
                }],
                "curator-model",
                "curator-provider",
            )),
            Ok(reply(
                Some(
                    "Consolidated beta into umbrella.\n\n```yaml\nconsolidations:\n  - from: beta\n    into: umbrella\n    reason: absorbed\nprunings: []\n```",
                ),
                Vec::new(),
                "curator-model",
                "curator-provider",
            )),
        ]);
        let runner = AuxiliaryCuratorRunner::with_backend(
            profile,
            Arc::clone(&backend) as Arc<dyn CuratorChatBackend>,
        );
        let result = run_curator_review(
            profile,
            &CuratorRunOptions {
                dry_run: false,
                consolidate: Some(true),
            },
            Some(&runner),
        );
        assert_eq!(result.llm_meta.error, None);
        assert_eq!(result.llm_meta.model, "curator-model");
        assert_eq!(result.llm_meta.provider, "curator-provider");
        assert_eq!(result.llm_meta.tool_calls.len(), 4);
        assert!(result.llm_meta.summary.contains("Consolidated beta"));
        let alpha = std::fs::read_to_string(profile.join("skills/alpha/SKILL.md")).unwrap();
        assert!(alpha.contains("Alpha body, improved."), "{alpha}");
        assert!(profile.join("skills/umbrella/SKILL.md").is_file());
        assert!(profile.join("skills/.archive/beta/SKILL.md").is_file());
        let payload: Value = serde_json::from_str(
            &std::fs::read_to_string(result.report_dir.unwrap().join("run.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["consolidated"].as_array().unwrap().len(), 1);
        assert_eq!(payload["consolidated"][0]["into"], "umbrella");

        let requests = backend.requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[0].tools.len(), 3);
        let tool_names: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(tool_names, ["skills_list", "skill_view", "skill_manage"]);
        assert!(requests[0].system_prompt.is_none());
        assert!(
            serde_json::to_string(&requests[0].messages[0])
                .unwrap()
                .contains("UMBRELLA-BUILDING")
        );
        assert!(requests[1].messages.iter().any(|message| matches!(
            message,
            Message::Tool { content, .. } if content.contains("Alpha body.")
        )));
        assert!(backend.calls.load(Ordering::SeqCst) == 5);
    }

    #[tokio::test]
    async fn tool_loop_is_bounded_and_surfaces_backend_errors() {
        let temp = profile_with_skills();
        let profile = temp.path();
        let looping = (0..8)
            .map(|_| {
                Ok(reply(
                    None,
                    vec![ToolCall {
                        id: "loop".into(),
                        name: "skills_list".into(),
                        arguments: json!({}),
                    }],
                    "m",
                    "p",
                ))
            })
            .collect::<Vec<_>>();
        let backend = ScriptedChat::new(looping);
        let runner = AuxiliaryCuratorRunner::with_backend(
            profile,
            Arc::clone(&backend) as Arc<dyn CuratorChatBackend>,
        )
        .with_max_turns(3);
        let request = CuratorReviewRequest {
            profile: profile.to_path_buf(),
            prompt: "review".into(),
            candidates: Vec::new(),
            dry_run: true,
        };
        let meta = runner.run_review_async(&request).await;
        assert_eq!(
            meta.error.as_deref(),
            Some("curator review exceeded 3 tool-call turns")
        );
        assert_eq!(meta.tool_calls.len(), 3);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 3);

        let failing = ScriptedChat::new(vec![Err("auxiliary curator call timed out".into())]);
        let runner = AuxiliaryCuratorRunner::with_backend(
            profile,
            Arc::clone(&failing) as Arc<dyn CuratorChatBackend>,
        );
        let meta = runner.run_review_async(&request).await;
        assert_eq!(
            meta.error.as_deref(),
            Some("auxiliary curator call timed out")
        );
        assert!(
            meta.summary
                .contains("error (auxiliary curator call timed out)")
        );
    }

    #[tokio::test]
    async fn unknown_tool_and_safe_dry_run_do_not_mutate() {
        let temp = profile_with_skills();
        let profile = temp.path();
        let backend = ScriptedChat::new(vec![
            Ok(reply(
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "terminal".into(),
                    arguments: json!({"command": "rm -rf skills"}),
                }],
                "m",
                "p",
            )),
            Ok(reply(Some("done"), Vec::new(), "m", "p")),
        ]);
        let runner = AuxiliaryCuratorRunner::with_backend(
            profile,
            Arc::clone(&backend) as Arc<dyn CuratorChatBackend>,
        );
        let result = run_curator_review(
            profile,
            &CuratorRunOptions {
                dry_run: true,
                consolidate: Some(true),
            },
            Some(&runner),
        );
        assert_eq!(result.llm_meta.error, None);
        let requests = backend.requests.lock().unwrap();
        let tool_messages: Vec<String> = requests[1]
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(
            tool_messages[0].contains("may only use skills_list"),
            "{tool_messages:?}"
        );
        assert!(
            serde_json::to_string(&requests[0].messages[0])
                .unwrap()
                .contains("DRY-RUN")
        );
        assert!(profile.join("skills/alpha/SKILL.md").is_file());
        assert!(profile.join("skills/beta/SKILL.md").is_file());
    }
}
