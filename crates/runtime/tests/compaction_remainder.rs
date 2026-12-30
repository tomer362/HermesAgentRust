#![forbid(unsafe_code)]

//! Remainder coverage for the strategy slice: post-turn micro-compaction through the native
//! runtime loop, durable guard cadence/failure state, and request-size token estimates that
//! include system prompt + tool-schema overhead.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::compaction::{self, Compaction, CompactionGuard, CompactionPolicy, TailMode};
use hermes_runtime::{
    AdapterError, Model, Session, SummaryRoute, TextOutput, ToolDispatcher, ToolPreparation,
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
    summaries: Vec<Vec<Value>>,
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

    async fn start_tool(&mut self, _call_id: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.1.lock().unwrap().rows.push(result.clone());
        Ok(())
    }
}

struct Script {
    replies: VecDeque<ModelReply>,
    summaries: VecDeque<Result<String, String>>,
    state: Arc<Mutex<State>>,
}

impl Script {
    fn new(state: &Arc<Mutex<State>>, reply: &str, summary: Result<&str, &str>) -> Self {
        let mut summaries = VecDeque::new();
        summaries.push_back(summary.map(str::to_owned).map_err(str::to_owned));
        Self {
            replies: VecDeque::from([text(reply)]),
            summaries,
            state: Arc::clone(state),
        }
    }
}

#[async_trait]
impl Model for Script {
    async fn reply(
        &mut self,
        _messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        Ok(self.replies.pop_front().expect("unexpected model reply"))
    }

    async fn summarize(&mut self, messages: &[Value]) -> Result<String, AdapterError> {
        self.state.lock().unwrap().summaries.push(messages.to_vec());
        self.summaries
            .pop_front()
            .expect("unexpected summary request")
            .map_err(|error| io::Error::other(error).into())
    }

    async fn summarize_counted_on(
        &mut self,
        _route: SummaryRoute,
        messages: &[Value],
    ) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
        Ok((self.summarize(messages).await?, None))
    }
}

struct NoTools;

#[async_trait]
impl ToolDispatcher for NoTools {
    fn prepare(&self, _call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Blocked("no tools".into()))
    }

    async fn invoke(&self, _call: &ToolCall, _history: &[Message]) -> Result<String, AdapterError> {
        unreachable!()
    }
}

fn text(reply: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![reply.to_owned()],
        reasoning: Vec::new(),
    }
}

fn history() -> Vec<Message> {
    let mut rows = Vec::new();
    for index in 0..4 {
        rows.push(Message::User {
            content: format!("question {index}"),
        });
        rows.push(Message::Assistant {
            content: format!("answer {index} {}", "z".repeat(2_500)),
            reasoning: Vec::new(),
        });
    }
    rows
}

async fn run_one(
    session: &mut Store,
    model: &mut Script,
    input: &str,
    policy: CompactionPolicy,
) -> Result<String, hermes_runtime::TurnError> {
    let (sender, mut receiver) = mpsc::channel(16);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let result = run_turn(
        session,
        model,
        &NoTools,
        TurnInput::New(input.to_owned()),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: 4,
            timeout: Duration::from_secs(5),
            compaction: Some(policy),
            max_input_tokens: None,
        },
    )
    .await
    .map(|committed| committed.response);
    drain.await.unwrap();
    result
}

fn micro_policy() -> CompactionPolicy {
    CompactionPolicy {
        context_length: 40_960,
        threshold_percent: 0.75,
        protect_first_n: 1,
        protect_last_n: 2,
        micro_compact: true,
        ..CompactionPolicy::default()
    }
}

#[tokio::test]
async fn post_turn_micro_compaction_rewrites_the_view_and_keeps_stored_rows() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut session = Store(SessionId::new_interactive(), Arc::clone(&state));
    let mut model = Script::new(&state, "final answer", Ok("ROLLING SUMMARY"));
    let reply = run_one(&mut session, &mut model, "narrow follow-up", micro_policy())
        .await
        .unwrap();
    assert_eq!(reply, "final answer");
    let state = state.lock().unwrap();
    // Stored rows stay append-only: four initial exchanges + user + assistant = 10 rows.
    assert_eq!(state.rows.len(), 10);
    // The micro summary request used the rolling-summary prompt.
    assert_eq!(state.summaries.len(), 1);
    assert!(
        state.summaries[0][1]["content"]
            .as_str()
            .unwrap()
            .contains("conversation summarization assistant")
            || state.summaries[0][0]["content"]
                .as_str()
                .unwrap()
                .contains("summarization assistant")
    );
    let saved = state
        .compaction
        .as_ref()
        .expect("micro compaction persisted");
    assert_eq!(saved.covered, 10);
    let texts: Vec<String> = saved
        .messages
        .iter()
        .map(|message| format!("{message:?}"))
        .collect();
    assert!(texts.iter().any(|text| text.contains("ROLLING SUMMARY")));
    assert!(texts.iter().any(|text| text.contains("narrow follow-up")));
    assert!(texts.iter().any(|text| text.contains("final answer")));
    assert!(
        !texts.iter().any(|text| text.contains("answer 0 zzz")),
        "oldest exchange should be absorbed: {texts:?}"
    );
    let guard = state.guard.clone().unwrap_or_default();
    assert_eq!(guard.micro_consecutive_failures, 0);
    assert_eq!(guard.micro_turns_since_pass, 0);
    assert_eq!(guard.micro_last_failure_cursor, -1);
}

#[tokio::test]
async fn micro_compaction_cadence_and_failures_persist_across_turns() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut session = Store(SessionId::new_interactive(), Arc::clone(&state));
    let policy = CompactionPolicy {
        micro_compact_every_n_turns: 2,
        ..micro_policy()
    };
    // Turn 1: cadence gate increments the durable counter without calling the summarizer.
    let mut first = Script::new(&state, "one", Err("unused"));
    run_one(&mut session, &mut first, "first", policy.clone())
        .await
        .unwrap();
    {
        let state = state.lock().unwrap();
        assert_eq!(state.summaries.len(), 0);
        assert!(state.compaction.is_none());
        assert_eq!(state.guard.as_ref().unwrap().micro_turns_since_pass, 1);
    }
    // Turn 2: a failing summary stores the failure state without failing the committed turn.
    let mut second = Script::new(&state, "two", Err("summary down"));
    assert_eq!(
        run_one(&mut session, &mut second, "second", policy.clone())
            .await
            .unwrap(),
        "two"
    );
    {
        let state = state.lock().unwrap();
        assert_eq!(state.summaries.len(), 1);
        assert!(state.compaction.is_none());
        let guard = state.guard.as_ref().unwrap();
        assert_eq!(guard.micro_consecutive_failures, 1);
        assert!(guard.micro_last_failure_cursor >= 0);
        assert_eq!(guard.micro_turns_since_pass, 0);
    }
    // Turn 3: cadence gates the next invocation and keeps the failure state.
    let mut third = Script::new(&state, "three", Err("unused"));
    assert_eq!(
        run_one(&mut session, &mut third, "third", policy.clone())
            .await
            .unwrap(),
        "three"
    );
    {
        let state = state.lock().unwrap();
        assert_eq!(state.summaries.len(), 1);
        assert!(state.compaction.is_none());
        let guard = state.guard.as_ref().unwrap();
        assert_eq!(guard.micro_consecutive_failures, 1);
        assert_eq!(guard.micro_turns_since_pass, 1);
    }
    // Turn 4: a healthy summary absorbs and clears the failure count.
    let mut fourth = Script::new(&state, "four", Ok("ROLLING SUMMARY"));
    assert_eq!(
        run_one(&mut session, &mut fourth, "fourth", policy.clone())
            .await
            .unwrap(),
        "four"
    );
    {
        let state = state.lock().unwrap();
        assert!(state.compaction.is_some());
        let guard = state.guard.as_ref().unwrap();
        assert_eq!(guard.micro_consecutive_failures, 0);
        assert_eq!(guard.micro_last_failure_cursor, -1);
        assert_eq!(guard.micro_turns_since_pass, 0);
    }
    // Turn 5: cadence increments again.
    let mut fifth = Script::new(&state, "five", Err("unused"));
    run_one(&mut session, &mut fifth, "fifth", policy)
        .await
        .unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.guard.as_ref().unwrap().micro_turns_since_pass, 1);
}

#[tokio::test]
async fn micro_compaction_is_skipped_when_checkpoint_required() {
    let state = Arc::new(Mutex::new(State {
        rows: history(),
        ..State::default()
    }));
    let mut session = Store(SessionId::new_interactive(), Arc::clone(&state));
    let policy = CompactionPolicy {
        checkpoint_required: true,
        ..micro_policy()
    };
    let mut model = Script::new(&state, "final", Err("unused"));
    run_one(&mut session, &mut model, "next", policy)
        .await
        .unwrap();
    let state = state.lock().unwrap();
    assert!(state.summaries.is_empty());
    assert!(state.compaction.is_none());
    assert_eq!(state.rows.len(), 10);
}

#[test]
fn request_estimate_includes_system_prompt_and_tool_schema_overhead() {
    let policy = CompactionPolicy {
        context_length: 4_000,
        ..CompactionPolicy::default()
    };
    let messages = vec![Message::User {
        content: "short question".into(),
    }];
    assert!(!policy.should_compact(&messages));
    assert!(!policy.should_compact_with_prompt(&messages, None));
    let system_prompt = "rule ".repeat(4_000);
    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "terminal",
            "description": "run a command ".repeat(500),
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
        }
    })];
    assert!(policy.should_compact_with_request(&messages, None, &system_prompt, &tools));
    // The transcript-only methods keep their existing semantics.
    assert!(!policy.should_compact_with_prompt(&messages, None));
    let measured = policy.estimate_request_tokens(&messages, &system_prompt, &tools);
    assert_eq!(
        measured,
        compaction::estimate_request_tokens(&messages, &system_prompt, &tools)
    );
    assert_eq!(
        measured,
        compaction::estimate_tokens_rough(&system_prompt)
            + compaction::estimate_messages_tokens(&messages)
            + compaction::estimate_tools_tokens(&tools)
    );
    // A provider real prompt floors the rough estimate.
    assert!(policy.should_compact_with_prompt(&messages, Some(3_500)));
    // Legacy tail remains selectable without changing the request estimate.
    let legacy = CompactionPolicy {
        tail_mode: TailMode::Legacy,
        summary_target_ratio: 0.25,
        ..policy
    };
    assert!(legacy.tail_token_budget() > 0);
}

#[test]
fn summary_request_samples_inputs_above_the_160k_cap_in_lean_mode_and_truncates_legacy() {
    // 32 turns with 6K-char tool/user bodies exceed the 160,000-char aggregate cap.
    let mut messages = Vec::new();
    for index in 0..32 {
        messages.push(Message::User {
            content: format!("question {index}: {}", "u".repeat(5_000)),
        });
        messages.push(Message::Assistant {
            content: format!("answer {index}: {}", "a".repeat(5_000)),
            reasoning: Vec::new(),
        });
    }
    let lean_policy = CompactionPolicy::default();
    let lean_window = compaction::whole_window(&messages, None, &lean_policy).expect("window");
    let lean_request = compaction::build_summary_request(&lean_window, &lean_policy).unwrap();
    assert!(lean_request.len() > 2, "lean request keeps typed turns");
    let serialized = serde_json::to_string(&lean_request).unwrap();
    assert!(
        serialized.contains("chars elided"),
        "oversized lean input must carry record-level elision markers"
    );
    assert!(serialized.contains("recover via session_search"));
    assert!(
        serialized.len() < 400_000,
        "sampled request stays bounded: {}",
        serialized.len()
    );

    let legacy_policy = CompactionPolicy {
        tail_mode: TailMode::Legacy,
        ..CompactionPolicy::default()
    };
    let legacy_window = compaction::whole_window(&messages, None, &legacy_policy).unwrap();
    let legacy_request = compaction::build_summary_request(&legacy_window, &legacy_policy).unwrap();
    assert_eq!(legacy_request.len(), 2, "legacy prompt is [system, user]");
    let source = legacy_request[1]["content"].as_str().unwrap();
    assert!(
        source.contains("summary input truncated: omitted"),
        "legacy flattened input stays bounded by the summary input marker"
    );
    assert!(source.len() < 170_000);
}
