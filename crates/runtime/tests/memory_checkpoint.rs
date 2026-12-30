#![forbid(unsafe_code)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::compaction::{
    self, Compaction, CompactionGuard, CompactionPolicy, checkpoint_unavailable,
};
use hermes_runtime::{
    AdapterError, Model, Session, TextOutput, ToolDispatcher, ToolPreparation, TurnError,
    TurnInput, TurnLimits, run_turn,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct State {
    rows: Vec<Message>,
    compaction: Option<Compaction>,
    guard: Option<CompactionGuard>,
}

struct Store(SessionId, Arc<Mutex<State>>);

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.0
    }
    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.1.lock().unwrap().rows.clone())
    }
    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.1.lock().unwrap().rows.extend_from_slice(messages);
        Ok(())
    }
    async fn compaction(&self) -> Result<Option<Compaction>, AdapterError> {
        Ok(self.1.lock().unwrap().compaction.clone())
    }
    async fn save_compaction(&mut self, compaction: &Compaction) -> Result<(), AdapterError> {
        self.1.lock().unwrap().compaction = Some(compaction.clone());
        Ok(())
    }
    async fn compaction_guard(&self) -> Result<Option<CompactionGuard>, AdapterError> {
        Ok(self.1.lock().unwrap().guard.clone())
    }
    async fn save_compaction_guard(&mut self, guard: &CompactionGuard) -> Result<(), AdapterError> {
        self.1.lock().unwrap().guard = Some(guard.clone());
        Ok(())
    }
    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }
    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }
    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.1.lock().unwrap().rows.push(result.clone());
        Ok(())
    }
}

struct ScriptedModel {
    summary: Option<Result<String, String>>,
    summary_usage: Option<TokenUsage>,
    reply: Option<ModelReply>,
    requests: Arc<Mutex<Vec<Vec<Value>>>>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn reply(
        &mut self,
        _messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        Ok(self.reply.take().expect("unexpected model call"))
    }
    async fn summarize(&mut self, messages: &[Value]) -> Result<String, AdapterError> {
        self.requests.lock().unwrap().push(messages.to_vec());
        self.summary
            .take()
            .expect("unexpected summary call")
            .map_err(|error| io::Error::other(error).into())
    }
    async fn summarize_counted(
        &mut self,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        Ok((self.summarize(messages).await?, self.summary_usage))
    }
}

type CompressCall = (Vec<Value>, Vec<Value>, bool);

struct MemoryTools {
    supports_checkpoint: bool,
    result: Result<String, String>,
    calls: Mutex<Vec<CompressCall>>,
}

#[async_trait]
impl ToolDispatcher for MemoryTools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Blocked("no tools".into()))
    }
    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        unreachable!()
    }
    fn supports_memory_pre_compress_checkpoint(&self) -> bool {
        self.supports_checkpoint
    }
    fn memory_pre_compress(
        &self,
        messages: &[Value],
        evidence: &[Value],
        require_checkpoint: bool,
    ) -> Result<String, String> {
        self.calls
            .lock()
            .unwrap()
            .push((messages.to_vec(), evidence.to_vec(), require_checkpoint));
        self.result.clone()
    }
}

fn text(reply: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![reply.to_owned()],
        reasoning: Vec::new(),
    }
}

fn long(label: &str) -> String {
    format!("{label}: {}", "lorem ipsum dolor sit amet ".repeat(80))
}

fn history() -> Vec<Message> {
    let mut rows = Vec::new();
    for index in 0..4 {
        rows.push(Message::User {
            content: long(&format!("question {index}")),
        });
        rows.push(Message::Assistant {
            content: long(&format!("answer {index}")),
            reasoning: Vec::new(),
        });
    }
    rows.push(Message::User {
        content: "direct latest user evidence".to_owned(),
    });
    rows.push(Message::AssistantToolCalls {
        calls: vec![ToolCall {
            id: "c1".to_owned(),
            name: "lookup".to_owned(),
            arguments: json!({"q": "x"}),
        }],
        content: Some("Scanning now".to_owned()),
        reasoning: Vec::new(),
    });
    rows.push(Message::Tool {
        tool_call_id: "c1".to_owned(),
        content: "tool secret output".to_owned(),
        effect_disposition: None,
    });
    rows.push(Message::Assistant {
        content: long("answer 4"),
        reasoning: Vec::new(),
    });
    rows
}

fn policy(checkpoint_required: bool) -> CompactionPolicy {
    CompactionPolicy {
        context_length: 4_000,
        checkpoint_required,
        ..CompactionPolicy::default()
    }
}

async fn run(
    state: &Arc<Mutex<State>>,
    model: &mut ScriptedModel,
    tools: &MemoryTools,
    policy: Option<CompactionPolicy>,
) -> Result<String, TurnError> {
    let mut session = Store(SessionId::new_interactive(), Arc::clone(state));
    let (sender, mut receiver) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let result = run_turn(
        &mut session,
        model,
        tools,
        TurnInput::New("next question".to_owned()),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: 4,
            timeout: Duration::from_secs(5),
            compaction: policy,
            max_input_tokens: None,
        },
    )
    .await
    .map(|committed| committed.response);
    drain.await.unwrap();
    result
}

fn model() -> ScriptedModel {
    ScriptedModel {
        summary: Some(Ok("SUMMARY BODY".to_owned())),
        summary_usage: None,
        reply: Some(text("fine")),
        requests: Arc::new(Mutex::new(Vec::new())),
    }
}

#[tokio::test]
async fn compaction_invokes_memory_checkpoint_and_injects_context_into_summary_request() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "auxiliary:\n  background_review:\n    focus: true\n",
    )
    .unwrap();
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut model = model();
    let tools = MemoryTools {
        supports_checkpoint: true,
        result: Ok("checkpoint: remember the user's tea preference".to_owned()),
        calls: Mutex::new(Vec::new()),
    };
    let reply = run(&state, &mut model, &tools, Some(policy(false)))
        .await
        .unwrap();
    assert_eq!(reply, "fine");

    let calls = tools.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (raw, evidence, require) = &calls[0];
    assert!(!require);
    assert!(raw.iter().any(|row| row["role"] == "tool"));
    assert!(
        raw.iter()
            .any(|row| row["role"] == "assistant" && row.get("tool_calls").is_some())
    );
    assert_eq!(evidence.len(), 12, "tool row dropped from direct evidence");
    assert!(evidence.iter().all(|row| row["role"] != "tool"));
    assert!(
        evidence
            .iter()
            .any(|row| row["content"] == "direct latest user evidence")
    );
    assert!(
        evidence.iter().any(|row| row["content"] == "Scanning now"),
        "{evidence:?}"
    );
    assert!(
        !evidence
            .iter()
            .any(|row| row["content"] == "tool secret output")
    );

    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let source = requests[0].last().unwrap()["content"].as_str().unwrap();
    assert!(source.contains("MEMORY PROVIDER CONTEXT"), "{source}");
    assert!(
        source.contains("checkpoint: remember the user's tea preference"),
        "{source}"
    );
    assert!(source.contains("<memory-provider-context>"), "{source}");

    let state = state.lock().unwrap();
    let saved = state.compaction.as_ref().expect("compaction committed");
    assert!(
        saved
            .messages
            .iter()
            .any(|message| format!("{message:?}").contains("SUMMARY BODY"))
    );
    assert_eq!(
        state.rows.len(),
        14,
        "history rows stay stored plus new user and reply"
    );
}

#[tokio::test]
async fn compaction_summary_request_carries_memory_context_section() {
    let messages = history();
    let policy = policy(false);
    let window = compaction::plan_window_with_session(&messages, &policy, "s1").unwrap();
    let request = compaction::build_summary_request_with_memory_context(
        &window,
        &policy,
        "checkpoint <context> & more",
    )
    .unwrap();
    let source = request.last().unwrap()["content"].as_str().unwrap();
    assert!(source.contains("MEMORY PROVIDER CONTEXT"));
    assert!(source.contains("\\u003ccontext\\u003e"));
    assert!(source.contains("\\u0026"));
    assert!(!source.contains("<context>"));
}

#[tokio::test]
async fn checkpoint_required_fails_closed_without_capable_provider() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut model = model();
    let tools = MemoryTools {
        supports_checkpoint: false,
        result: Ok(String::new()),
        calls: Mutex::new(Vec::new()),
    };
    let error = run(&state, &mut model, &tools, Some(policy(true)))
        .await
        .unwrap_err();
    let TurnError::Blocked(message) = error else {
        panic!("expected blocked turn, got {error:?}");
    };
    assert!(
        message.starts_with("BLOCKED_MISSING_PREREQUISITE:"),
        "{message}"
    );
    assert!(
        message.contains("compression.checkpoint_required"),
        "{message}"
    );
    assert!(tools.calls.lock().unwrap().is_empty());
    assert!(model.summary.is_some(), "no summary model call");
    assert!(state.lock().unwrap().compaction.is_none());
    assert_eq!(
        state.lock().unwrap().rows.len(),
        13,
        "the turn's user row is saved; no compaction rows are written"
    );
}

#[tokio::test]
async fn checkpoint_provider_failure_blocks_required_compaction() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut model = model();
    let tools = MemoryTools {
        supports_checkpoint: true,
        result: Err("durable store unreachable".to_owned()),
        calls: Mutex::new(Vec::new()),
    };
    let error = run(&state, &mut model, &tools, Some(policy(true)))
        .await
        .unwrap_err();
    let TurnError::Blocked(message) = error else {
        panic!("expected blocked turn, got {error:?}");
    };
    assert!(
        message.starts_with("BLOCKED_MISSING_PREREQUISITE:"),
        "{message}"
    );
    assert!(
        message.contains("provider checkpoint API v2 failed"),
        "{message}"
    );
    assert!(message.contains("durable store unreachable"), "{message}");
    assert_eq!(tools.calls.lock().unwrap().len(), 1);
    assert!(tools.calls.lock().unwrap()[0].2);
    assert!(model.summary.is_some(), "summary model not called");
    assert!(state.lock().unwrap().compaction.is_none());
}

#[tokio::test]
async fn best_effort_provider_failure_still_compacts() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut model = model();
    let tools = MemoryTools {
        supports_checkpoint: false,
        result: Err("legacy failure".to_owned()),
        calls: Mutex::new(Vec::new()),
    };
    let reply = run(&state, &mut model, &tools, Some(policy(false)))
        .await
        .unwrap();
    assert_eq!(reply, "fine");
    assert_eq!(tools.calls.lock().unwrap().len(), 1);
    assert!(state.lock().unwrap().compaction.is_some());
}

#[test]
fn checkpoint_error_shapes_match_upstream() {
    assert_eq!(
        checkpoint_unavailable("no active provider", true),
        "BLOCKED_MISSING_PREREQUISITE: required pre-compress checkpoint unavailable: no active provider. Recover by set compression.checkpoint_required: false, or switch to a memory provider that implements checkpoint API v2"
    );
    assert_eq!(
        checkpoint_unavailable("boom", false),
        "BLOCKED_MISSING_PREREQUISITE: required pre-compress checkpoint unavailable: boom"
    );
}
