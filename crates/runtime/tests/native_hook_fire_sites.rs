#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::native_hooks::ApprovalHookDetails;
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation, TurnHooks, TurnInput, TurnLimits, run_turn,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;
type Events = Arc<Mutex<Vec<(String, Value)>>>;

struct Store {
    id: SessionId,
    history: History,
}

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.id
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.history.lock().unwrap().clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.history.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, _: &Message) -> Result<(), AdapterError> {
        Ok(())
    }
}

struct ScriptedModel {
    replies: VecDeque<Result<ModelReply, String>>,
    summaries: VecDeque<Result<String, String>>,
    route: Option<hermes_runtime::pricing::BillingRoute>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn reply(
        &mut self,
        _: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        match self
            .replies
            .pop_front()
            .expect("scripted model replies exhausted")
        {
            Ok(reply) => Ok(reply),
            Err(message) => Err(io::Error::other(message).into()),
        }
    }

    fn billing_route(&self) -> Option<hermes_runtime::pricing::BillingRoute> {
        self.route.clone()
    }

    async fn summarize(&mut self, _: &[serde_json::Value]) -> Result<String, AdapterError> {
        match self
            .summaries
            .pop_front()
            .expect("scripted model summaries exhausted")
        {
            Ok(summary) => Ok(summary),
            Err(message) => Err(io::Error::other(message).into()),
        }
    }
}

#[derive(Default)]
struct RecordingHooks {
    events: Events,
    pre_verify_replies: Mutex<VecDeque<Option<Value>>>,
}

impl RecordingHooks {
    fn push_pre_verify(&self, reply: Option<Value>) {
        self.pre_verify_replies.lock().unwrap().push_back(reply);
    }

    fn names(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn payloads(&self, name: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, _)| event == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }
}

#[async_trait]
impl TurnHooks for RecordingHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.events.lock().unwrap().push((name.to_owned(), payload));
        if name == "pre_verify" {
            return match self
                .pre_verify_replies
                .lock()
                .unwrap()
                .pop_front()
                .flatten()
            {
                Some(reply) => vec![reply],
                None => Vec::new(),
            };
        }
        Vec::new()
    }
}

struct TestTools {
    hooks: Arc<RecordingHooks>,
    platform: String,
    changed_paths: Vec<String>,
    max_nudges: usize,
    coding: bool,
    verify_nudges: Mutex<VecDeque<Option<String>>>,
    verify_attempts: Mutex<Vec<usize>>,
    detail: Option<ApprovalHookDetails>,
    surface: String,
    effect: ToolEffect,
    approval: ApprovalDecision,
}

impl TestTools {
    fn new(hooks: Arc<RecordingHooks>) -> Self {
        Self {
            hooks,
            platform: "cli".to_owned(),
            changed_paths: Vec::new(),
            max_nudges: hermes_runtime::native_hooks::DEFAULT_MAX_VERIFY_NUDGES,
            coding: false,
            verify_nudges: Mutex::new(VecDeque::new()),
            verify_attempts: Mutex::new(Vec::new()),
            detail: None,
            surface: "cli".to_owned(),
            effect: ToolEffect::ReplaySafe,
            approval: ApprovalDecision::Approved,
        }
    }
}

#[async_trait]
impl ToolDispatcher for TestTools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(self.effect))
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        Ok("tool-result".to_owned())
    }

    fn turn_hooks(&self) -> Option<&dyn TurnHooks> {
        Some(self.hooks.as_ref())
    }

    fn verification_stop_nudge(&self, _: &str, attempts: usize) -> Option<String> {
        self.verify_attempts.lock().unwrap().push(attempts);
        self.verify_nudges.lock().unwrap().pop_front().flatten()
    }

    fn turn_changed_paths(&self) -> Vec<String> {
        self.changed_paths.clone()
    }

    fn max_verify_nudges(&self) -> usize {
        self.max_nudges
    }

    fn verify_coding_context(&self) -> bool {
        self.coding
    }

    fn hook_platform(&self) -> String {
        self.platform.clone()
    }

    fn approval_hook_details(&self, _: &ToolCall) -> Option<ApprovalHookDetails> {
        self.detail.clone()
    }

    fn approval_hook_surface(&self) -> String {
        self.surface.clone()
    }

    async fn approve_external(&self, _: &SessionId, _: &ToolCall) -> ApprovalDecision {
        self.approval
    }
}

fn text_reply(text: &str) -> Result<ModelReply, String> {
    Ok(ModelReply::Text {
        chunks: vec![text.to_owned()],
        reasoning: Vec::new(),
    })
}

fn tool_call_reply() -> Result<ModelReply, String> {
    Ok(ModelReply::ToolCalls {
        reasoning: Vec::new(),
        calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: "external_tool".to_owned(),
            arguments: json!({"command": "echo hi"}),
        }],
        content: None,
    })
}

fn route() -> hermes_runtime::pricing::BillingRoute {
    hermes_runtime::pricing::BillingRoute {
        provider: "demo".to_owned(),
        model: "demo-model".to_owned(),
        base_url: "https://example.invalid/v1".to_owned(),
    }
}

fn limits(max_model_calls: usize) -> TurnLimits {
    TurnLimits {
        max_model_calls,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

async fn run(
    replies: Vec<Result<ModelReply, String>>,
    tools: &TestTools,
    max_model_calls: usize,
) -> (
    Result<hermes_runtime::CommittedTurn, hermes_runtime::TurnError>,
    History,
) {
    run_script(
        vec![],
        replies,
        tools,
        limits(max_model_calls),
        History::default(),
    )
    .await
}

async fn run_script(
    summaries: Vec<Result<String, String>>,
    replies: Vec<Result<ModelReply, String>>,
    tools: &TestTools,
    limits: TurnLimits,
    history: History,
) -> (
    Result<hermes_runtime::CommittedTurn, hermes_runtime::TurnError>,
    History,
) {
    let mut session = Store {
        id: SessionId::new_interactive(),
        history: Arc::clone(&history),
    };
    let mut model = ScriptedModel {
        replies: replies.into(),
        summaries: summaries.into(),
        route: Some(route()),
    };
    let (events, _receiver) = mpsc::channel(32);
    let result = run_turn(
        &mut session,
        &mut model,
        tools,
        TurnInput::New("hello".to_owned()),
        events,
        CancellationToken::new(),
        limits,
    )
    .await;
    (result, history)
}

#[tokio::test]
async fn api_request_observers_fire_around_turn_model_calls() {
    let hooks = Arc::new(RecordingHooks::default());
    let tools = TestTools::new(Arc::clone(&hooks));
    let (result, _) = run(vec![text_reply("hello")], &tools, 2).await;
    assert_eq!(result.unwrap().response, "hello");

    let names = hooks.names();
    let pre_index = names
        .iter()
        .position(|name| name == "pre_api_request")
        .unwrap();
    let post_index = names
        .iter()
        .position(|name| name == "post_api_request")
        .unwrap();
    assert!(pre_index < post_index, "{names:?}");
    assert!(names.contains(&"on_session_start".to_owned()));
    assert_eq!(names.last().map(String::as_str), Some("on_session_end"));

    let pre = &hooks.payloads("pre_api_request")[0];
    assert_eq!(pre["platform"], "cli");
    assert_eq!(pre["model"], "demo-model");
    assert_eq!(pre["provider"], "demo");
    assert_eq!(pre["base_url"], "https://example.invalid/v1");
    assert_eq!(pre["api_call_count"], 1);
    assert_eq!(pre["request_messages"].as_array().unwrap().len(), 1);
    assert!(pre["started_at"].as_f64().unwrap() > 0.0);

    let post = &hooks.payloads("post_api_request")[0];
    assert_eq!(post["finish_reason"], "stop");
    assert_eq!(post["assistant_content_chars"], 5);
    assert_eq!(post["response"]["assistant_message"]["content"], "hello");
    assert!(post["api_duration"].as_f64().unwrap() >= 0.0);
}

#[tokio::test]
async fn api_request_error_observer_fires_on_provider_failure() {
    let hooks = Arc::new(RecordingHooks::default());
    let tools = TestTools::new(Arc::clone(&hooks));
    let (result, _) = run(vec![Err("provider exploded".to_owned())], &tools, 2).await;
    assert!(result.is_err());
    assert!(hooks.payloads("post_api_request").is_empty());
    let errors = hooks.payloads("api_request_error");
    assert_eq!(errors.len(), 1);
    let error = &errors[0];
    assert_eq!(error["platform"], "cli");
    assert_eq!(error["model"], "demo-model");
    assert_eq!(error["error"]["type"], "adapter_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("provider exploded"),
        "{error}"
    );
    let names = hooks.names();
    assert!(names.contains(&"on_session_end".to_owned()), "{names:?}");
}

#[tokio::test]
async fn approval_observers_fire_for_external_tool_approval() {
    let hooks = Arc::new(RecordingHooks::default());
    let mut tools = TestTools::new(Arc::clone(&hooks));
    tools.effect = ToolEffect::External;
    tools.approval = ApprovalDecision::Denied;
    tools.surface = "cli".to_owned();
    tools.detail = Some(ApprovalHookDetails {
        tool: "external_tool".to_owned(),
        description: "Run the external test tool".to_owned(),
        pattern_key: "tool:external_tool".to_owned(),
    });
    let (result, history) = run(
        vec![tool_call_reply(), text_reply("after denial")],
        &tools,
        3,
    )
    .await;
    assert_eq!(result.unwrap().response, "after denial");

    let pre = hooks.payloads("pre_approval_request");
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["description"], "Run the external test tool");
    assert_eq!(pre[0]["pattern_key"], "tool:external_tool");
    assert_eq!(pre[0]["surface"], "cli");
    assert_eq!(pre[0]["command"], "echo hi");
    assert_eq!(pre[0]["tool_call_id"], "call-1");
    let post = hooks.payloads("post_approval_response");
    assert_eq!(post.len(), 1);
    assert_eq!(post[0]["choice"], "denied");
    assert_eq!(post[0]["decided_by"], "native");
    let names = hooks.names();
    let pre_at = names
        .iter()
        .position(|name| name == "pre_approval_request")
        .unwrap();
    let post_at = names
        .iter()
        .position(|name| name == "post_approval_response")
        .unwrap();
    assert!(pre_at < post_at, "{names:?}");
    assert!(history.lock().unwrap().iter().any(
        |message| matches!(message, Message::Tool { content, .. } if content.contains("denied"))
    ));
}

#[tokio::test]
async fn pre_verify_hook_continues_stop_with_changed_paths_and_attempt_bound() {
    let hooks = Arc::new(RecordingHooks::default());
    hooks.push_pre_verify(Some(
        json!({"action": "continue", "message": "run the tests"}),
    ));
    hooks.push_pre_verify(None);
    let mut tools = TestTools::new(Arc::clone(&hooks));
    tools.changed_paths = vec!["changed.py".to_owned()];
    tools.coding = true;
    tools.max_nudges = 2;
    let (result, history) = run(
        vec![text_reply("candidate one"), text_reply("verified final")],
        &tools,
        3,
    )
    .await;
    assert_eq!(result.unwrap().response, "verified final");
    let payloads = hooks.payloads("pre_verify");
    assert_eq!(payloads.len(), 2, "{payloads:?}");
    assert_eq!(payloads[0]["attempt"], 0);
    assert_eq!(payloads[0]["changed_paths"], json!(["changed.py"]));
    assert_eq!(payloads[0]["coding"], true);
    assert_eq!(payloads[0]["platform"], "cli");
    assert_eq!(payloads[1]["attempt"], 1);
    assert_eq!(payloads[1]["final_response"], "verified final");
    let history = history.lock().unwrap();
    assert_eq!(history.len(), 2);
    assert!(
        matches!(&history[1], Message::Assistant { content, .. } if content == "verified final")
    );
}

#[tokio::test]
async fn pre_verify_continue_is_bounded_by_max_verify_nudges() {
    let hooks = Arc::new(RecordingHooks::default());
    hooks.push_pre_verify(Some(
        json!({"decision": "block", "reason": "one more check"}),
    ));
    hooks.push_pre_verify(Some(
        json!({"action": "continue", "message": "must not fire"}),
    ));
    let mut tools = TestTools::new(Arc::clone(&hooks));
    tools.changed_paths = vec!["changed.py".to_owned()];
    tools.max_nudges = 1;
    let (result, _) = run(
        vec![text_reply("candidate one"), text_reply("candidate two")],
        &tools,
        4,
    )
    .await;
    assert_eq!(result.unwrap().response, "candidate two");
    assert_eq!(hooks.payloads("pre_verify").len(), 1);
}

#[tokio::test]
async fn verify_on_stop_nudge_runs_before_pre_verify_hook() {
    let hooks = Arc::new(RecordingHooks::default());
    hooks.push_pre_verify(None);
    let mut tools = TestTools::new(Arc::clone(&hooks));
    tools.changed_paths = vec!["changed.py".to_owned()];
    tools
        .verify_nudges
        .lock()
        .unwrap()
        .push_back(Some("verify evidence".to_owned()));
    let (result, _) = run(
        vec![text_reply("candidate one"), text_reply("final")],
        &tools,
        3,
    )
    .await;
    assert_eq!(result.unwrap().response, "final");
    // The pre_verify hook ran only after verify-on-stop declined on the second stop.
    assert_eq!(hooks.payloads("pre_verify").len(), 1);
    assert_eq!(*tools.verify_attempts.lock().unwrap(), vec![0, 1]);
}

#[tokio::test]
async fn post_compaction_observer_fires_on_committed_compaction() {
    let hooks = Arc::new(RecordingHooks::default());
    let tools = TestTools::new(Arc::clone(&hooks));
    let history = History::default();
    {
        let mut rows = history.lock().unwrap();
        for index in 0..4 {
            rows.push(Message::User {
                content: format!(
                    "question {index}: {}",
                    "lorem ipsum dolor sit amet ".repeat(80)
                ),
            });
            rows.push(Message::Assistant {
                content: format!(
                    "answer {index}: {}",
                    "lorem ipsum dolor sit amet ".repeat(80)
                ),
                reasoning: Vec::new(),
            });
        }
    }
    let policy = hermes_runtime::compaction::CompactionPolicy {
        context_length: 4_000,
        ..Default::default()
    };
    let limits = TurnLimits {
        max_model_calls: 4,
        timeout: Duration::from_secs(5),
        compaction: Some(policy),
        max_input_tokens: None,
    };
    let (result, _) = run_script(
        vec![Ok("SUMMARY BODY".to_owned())],
        vec![text_reply("fine")],
        &tools,
        limits,
        Arc::clone(&history),
    )
    .await;
    assert_eq!(result.unwrap().response, "fine");
    let payloads = hooks.payloads("post_compaction");
    assert_eq!(payloads.len(), 1, "{payloads:?}");
    let payload = &payloads[0];
    assert_eq!(payload["kind"], "summarize");
    assert_eq!(payload["reason"], "threshold");
    assert_eq!(payload["old_session_id"], "");
    assert!(!payload["session_id"].as_str().unwrap().is_empty());
    assert!(payload["before_tokens"].as_u64().unwrap() > payload["after_tokens"].as_u64().unwrap());
    assert!(payload["messages_removed"].as_u64().unwrap() > 0);
}
