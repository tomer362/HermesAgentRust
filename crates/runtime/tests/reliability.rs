#![forbid(unsafe_code)]

//! Deterministic response-reliability tests: scripted fake models, a manual retry clock and
//! in-memory sessions cover repetition, truncation, empty-response and compaction-budget ladders.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::compaction::{self, Compaction, CompactionGuard, CompactionPolicy};
use hermes_runtime::pricing::BillingRoute;
use hermes_runtime::reliability::empty::EmptyResponsePolicy;
use hermes_runtime::reliability::prompts;
use hermes_runtime::reliability::truncation::TruncationPolicy;
use hermes_runtime::reliability::{ManualClock, ReliabilityPolicy};
use hermes_runtime::{
    AdapterError, Model, Session, TextOutput, ToolDispatcher, ToolEffect, ToolPreparation,
    TurnError, TurnInput, TurnLimits, run_turn, run_turn_with_policy,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Store {
    id: SessionId,
    state: Arc<Mutex<SessionState>>,
}

#[derive(Default)]
struct SessionState {
    rows: Vec<Message>,
    compaction: Option<Compaction>,
    guard: Option<CompactionGuard>,
}

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.id
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.state.lock().unwrap().rows.clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.state.lock().unwrap().rows.extend_from_slice(messages);
        Ok(())
    }

    async fn compaction(&self) -> Result<Option<Compaction>, AdapterError> {
        Ok(self.state.lock().unwrap().compaction.clone())
    }

    async fn save_compaction(&mut self, compaction: &Compaction) -> Result<(), AdapterError> {
        self.state.lock().unwrap().compaction = Some(compaction.clone());
        Ok(())
    }

    async fn compaction_guard(&self) -> Result<Option<CompactionGuard>, AdapterError> {
        Ok(self.state.lock().unwrap().guard.clone())
    }

    async fn save_compaction_guard(&mut self, guard: &CompactionGuard) -> Result<(), AdapterError> {
        self.state.lock().unwrap().guard = Some(guard.clone());
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.state.lock().unwrap().rows.push(result.clone());
        Ok(())
    }
}

fn store() -> (Store, Arc<Mutex<SessionState>>) {
    let state = Arc::new(Mutex::new(SessionState::default()));
    (
        Store {
            id: SessionId::new_interactive(),
            state: Arc::clone(&state),
        },
        state,
    )
}

#[derive(Clone)]
struct Step {
    reply: ModelReply,
    usage: Option<TokenUsage>,
}

impl Step {
    fn text(text: &str) -> Self {
        Self {
            reply: ModelReply::Text {
                chunks: vec![text.to_owned()],
                reasoning: Vec::new(),
            },
            usage: None,
        }
    }

    fn reply(reply: ModelReply) -> Self {
        Self { reply, usage: None }
    }

    fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }
}

struct ScriptModel {
    steps: VecDeque<Step>,
    requests: Vec<Vec<Message>>,
    caps: Vec<Option<u64>>,
    summaries: Vec<String>,
    summary_reply: Option<String>,
    route: Option<BillingRoute>,
}

impl ScriptModel {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: steps.into(),
            requests: Vec::new(),
            caps: Vec::new(),
            summaries: Vec::new(),
            summary_reply: Some("SUMMARY BODY".into()),
            route: Some(BillingRoute {
                provider: "test".into(),
                model: "scripted".into(),
                base_url: String::new(),
            }),
        }
    }
}

#[async_trait]
impl Model for ScriptModel {
    async fn reply(
        &mut self,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.requests.push(messages.to_vec());
        let step = self
            .steps
            .pop_front()
            .ok_or_else(|| -> AdapterError { io::Error::other("script exhausted").into() })?;
        if let Some(usage) = step.usage {
            output.report_usage(usage).await.map_err(io::Error::other)?;
        }
        Ok(step.reply)
    }

    fn set_max_output_tokens(&mut self, cap: Option<u64>) {
        self.caps.push(cap);
    }

    async fn summarize(&mut self, _messages: &[Value]) -> Result<String, AdapterError> {
        self.summaries.push("summary".into());
        self.summary_reply
            .take()
            .ok_or_else(|| -> AdapterError { io::Error::other("unexpected summary call").into() })
    }

    fn billing_route(&self) -> Option<BillingRoute> {
        self.route.clone()
    }
}

struct RecorderTools {
    invoked: Arc<Mutex<Vec<String>>>,
}

impl RecorderTools {
    fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let invoked = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                invoked: Arc::clone(&invoked),
            },
            invoked,
        )
    }
}

#[async_trait]
impl ToolDispatcher for RecorderTools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn invoke(&self, call: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        self.invoked.lock().unwrap().push(call.id.clone());
        Ok("tool-result".into())
    }
}

fn limits(max_model_calls: usize, compaction: Option<CompactionPolicy>) -> TurnLimits {
    TurnLimits {
        max_model_calls,
        timeout: Duration::from_secs(5),
        compaction,
        max_input_tokens: None,
    }
}

fn policy_with_clock(clock: Arc<ManualClock>) -> ReliabilityPolicy {
    ReliabilityPolicy {
        clock,
        ..ReliabilityPolicy::default()
    }
}

async fn run_policy(
    model: &mut ScriptModel,
    tools: &RecorderTools,
    limits: TurnLimits,
    policy: ReliabilityPolicy,
) -> (
    Result<hermes_runtime::CommittedTurn, TurnError>,
    Arc<Mutex<SessionState>>,
) {
    let (mut session, state) = store();
    let (events, _receiver) = mpsc::channel(256);
    let result = run_turn_with_policy(
        &mut session,
        model,
        tools,
        TurnInput::New("Hi".into()),
        events,
        CancellationToken::new(),
        limits,
        policy,
    )
    .await;
    (result, state)
}

fn looped(chars: usize) -> String {
    let line = "I keep saying the very same sentence over and over again.\n";
    line.repeat(chars / line.len() + 1)
}

#[tokio::test]
async fn runaway_completed_reply_is_replaced_with_the_repetition_notice() {
    let mut model = ScriptModel::new(vec![Step::text(&looped(20_000))]);
    let (tools, invoked) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(2, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let committed = result.unwrap();
    assert!(
        committed
            .response
            .contains("so the repeated output was discarded")
    );
    assert!(!committed.response.contains("I keep saying"));
    assert!(invoked.lock().unwrap().is_empty());
    let saved = state.lock().unwrap();
    assert!(
        matches!(saved.rows.last(), Some(Message::Assistant { content, .. }) if content.contains("Repetition Detected"))
    );
}

#[tokio::test]
async fn asked_for_repetition_below_runaway_scale_is_delivered() {
    let expected = looped(4_000);
    let mut model = ScriptModel::new(vec![Step::text(&expected)]);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(2, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    assert_eq!(result.unwrap().response, expected);
}

#[tokio::test]
async fn truncated_text_continues_with_nudge_and_stitches_request_only_fragments() {
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Truncated {
            text: "Hello ".into(),
            tool_calls: Vec::new(),
            reasoning: Vec::new(),
        }),
        Step::reply(ModelReply::Truncated {
            text: "wor".into(),
            tool_calls: Vec::new(),
            reasoning: Vec::new(),
        }),
        Step::text("ld."),
    ]);
    let (tools, _) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let committed = result.unwrap();
    assert_eq!(committed.response, "Hello wor\nld.");
    assert_eq!(model.requests.len(), 3);
    assert_eq!(
        model.requests[1],
        vec![
            Message::User {
                content: "Hi".into(),
            },
            Message::Assistant {
                content: "Hello ".into(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: prompts::OUTPUT_LIMIT_NUDGE.into()
            },
        ]
    );
    let saved = state.lock().unwrap();
    assert_eq!(
        saved.rows,
        vec![
            Message::User {
                content: "Hi".into()
            },
            Message::Assistant {
                content: "Hello wor\nld.".into(),
                reasoning: Vec::new(),
            },
        ],
        "continuation scaffolding must not become durable rows"
    );
}

#[tokio::test]
async fn fourth_truncation_keeps_the_stitched_partial() {
    let steps = (0..4)
        .map(|_| {
            Step::reply(ModelReply::Truncated {
                text: "more ".into(),
                tool_calls: Vec::new(),
                reasoning: Vec::new(),
            })
        })
        .collect();
    let mut model = ScriptModel::new(steps);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(6, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    assert_eq!(result.unwrap().response, "more more more more");
    assert_eq!(model.requests.len(), 4);
}

#[tokio::test]
async fn thinking_only_truncation_aborts_without_continuation() {
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Truncated {
        text: "<think>pondering".into(),
        tool_calls: Vec::new(),
        reasoning: Vec::new(),
    })]);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let response = result.unwrap().response;
    assert!(response.contains("Thinking Budget Exhausted"), "{response}");
    assert_eq!(model.requests.len(), 1);
}

#[tokio::test]
async fn repetition_dominated_truncation_aborts_before_any_continuation() {
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Truncated {
        text: looped(1_200),
        tool_calls: Vec::new(),
        reasoning: Vec::new(),
    })]);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let response = result.unwrap().response;
    assert!(response.contains("so continuing would only produce more repeated text"));
    assert_eq!(model.requests.len(), 1);
}

#[tokio::test]
async fn truncated_tool_calls_boost_the_cap_and_never_execute_incomplete_arguments() {
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({"text": "hi"}),
    };
    let steps = (0..5)
        .map(|_| {
            Step::reply(ModelReply::Truncated {
                text: String::new(),
                tool_calls: vec![call.clone()],
                reasoning: Vec::new(),
            })
        })
        .collect();
    let mut model = ScriptModel::new(steps);
    let (tools, invoked) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(8, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let response = result.unwrap().response;
    assert!(response.contains("Hermes didn't run the incomplete action"));
    assert!(invoked.lock().unwrap().is_empty());
    let caps: Vec<u64> = model.caps.iter().flatten().copied().collect();
    assert_eq!(caps, vec![8192, 16384, 32768, 32768]);
    assert_eq!(model.requests.len(), 5);
    assert!(
        state
            .lock()
            .unwrap()
            .rows
            .iter()
            .all(|message| !matches!(message, Message::AssistantToolCalls { .. })),
        "truncated tool calls must never be persisted as intents"
    );
}

#[tokio::test]
async fn truncated_tool_retry_then_valid_call_executes_under_existing_approval_policy() {
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({"text": "hi"}),
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Truncated {
            text: String::new(),
            tool_calls: vec![call.clone()],
            reasoning: Vec::new(),
        }),
        Step::reply(ModelReply::ToolCalls {
            calls: vec![call],
            content: None,
            reasoning: Vec::new(),
        }),
        Step::text("done"),
    ]);
    let (tools, invoked) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    assert_eq!(result.unwrap().response, "done");
    assert_eq!(invoked.lock().unwrap().as_slice(), &["call-1"]);
    let caps: Vec<u64> = model.caps.iter().flatten().copied().collect();
    assert_eq!(caps, vec![8192]);
}

#[tokio::test]
async fn prompt_filling_the_window_ends_a_truncation_before_continuing() {
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Truncated {
            text: "part ".into(),
            tool_calls: Vec::new(),
            reasoning: Vec::new(),
        })
        .with_usage(TokenUsage {
            input_tokens: 900,
            output_tokens: 100,
            ..TokenUsage::default()
        }),
    ]);
    let (tools, _) = RecorderTools::new();
    let policy = CompactionPolicy {
        context_length: 1_000,
        ..CompactionPolicy::default()
    };
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, Some(policy)),
        ReliabilityPolicy::legacy(),
    )
    .await;
    let response = result.unwrap().response;
    assert!(response.contains("Context window full"), "{response}");
    assert!(
        response.contains("900 of this model's 1000-token"),
        "{response}"
    );
    assert_eq!(model.requests.len(), 1);
}

#[tokio::test]
async fn empty_replies_retry_with_backoff_and_recover_without_storing_failed_rows() {
    let clock = Arc::new(ManualClock::new(1_000.0));
    let generated = TokenUsage {
        input_tokens: 100,
        output_tokens: 1,
        ..TokenUsage::default()
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Text {
            chunks: vec![String::new()],
            reasoning: Vec::new(),
        })
        .with_usage(generated),
        Step::reply(ModelReply::Text {
            chunks: Vec::new(),
            reasoning: Vec::new(),
        })
        .with_usage(generated),
        Step::text("done"),
    ]);
    let (tools, _) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(2, None),
        policy_with_clock(Arc::clone(&clock)),
    )
    .await;
    assert_eq!(result.unwrap().response, "done");
    assert_eq!(model.requests.len(), 3);
    assert_eq!(
        clock.sleeps(),
        vec![Duration::from_secs(5), Duration::from_secs(10)]
    );
    let saved = state.lock().unwrap();
    assert_eq!(
        saved.rows,
        vec![
            Message::User {
                content: "Hi".into()
            },
            Message::Assistant {
                content: "done".into(),
                reasoning: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn deterministic_empty_skips_remaining_paid_retries() {
    let clock = Arc::new(ManualClock::new(1_000.0));
    let zero_output = TokenUsage {
        input_tokens: 100,
        output_tokens: 0,
        ..TokenUsage::default()
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Text {
            chunks: vec![String::new()],
            reasoning: Vec::new(),
        })
        .with_usage(zero_output),
        Step::reply(ModelReply::Text {
            chunks: vec![String::new()],
            reasoning: Vec::new(),
        })
        .with_usage(zero_output),
    ]);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        policy_with_clock(Arc::clone(&clock)),
    )
    .await;
    assert!(matches!(result, Err(TurnError::Empty)));
    assert_eq!(
        model.requests.len(),
        2,
        "deterministic-empty short-circuits"
    );
    assert_eq!(clock.sleeps(), vec![Duration::from_secs(5)]);
}

#[tokio::test]
async fn costly_empty_reply_reduces_the_retry_budget_to_one() {
    let clock = Arc::new(ManualClock::new(1_000.0));
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::Text {
            chunks: vec![String::new()],
            reasoning: Vec::new(),
        })
        .with_usage(TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1,
            ..TokenUsage::default()
        }),
        Step::reply(ModelReply::Text {
            chunks: vec![String::new()],
            reasoning: Vec::new(),
        })
        .with_usage(TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1,
            ..TokenUsage::default()
        }),
    ]);
    model.route = Some(BillingRoute {
        provider: "anthropic".into(),
        model: "claude-sonnet-4-5".into(),
        base_url: String::new(),
    });
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        policy_with_clock(Arc::clone(&clock)),
    )
    .await;
    assert!(matches!(result, Err(TurnError::Empty)));
    assert_eq!(model.requests.len(), 2, "expensive attempts get one retry");
    assert_eq!(clock.sleeps(), vec![Duration::from_secs(5)]);
}

#[tokio::test]
async fn empty_retry_budget_is_bounded_when_every_attempt_is_empty() {
    let clock = Arc::new(ManualClock::new(1_000.0));
    let generated = TokenUsage {
        input_tokens: 100,
        output_tokens: 1,
        ..TokenUsage::default()
    };
    let steps = (0..4)
        .map(|_| {
            Step::reply(ModelReply::Text {
                chunks: vec![String::new()],
                reasoning: Vec::new(),
            })
            .with_usage(generated)
        })
        .collect();
    let mut model = ScriptModel::new(steps);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(
        &mut model,
        &tools,
        limits(8, None),
        policy_with_clock(Arc::clone(&clock)),
    )
    .await;
    assert!(matches!(result, Err(TurnError::Empty)));
    assert_eq!(model.requests.len(), 4, "initial attempt + three retries");
    assert_eq!(
        clock.sleeps(),
        vec![
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(20)
        ]
    );
}

#[tokio::test]
async fn legacy_entry_point_keeps_provider_owned_empty_behavior() {
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Text {
        chunks: vec![String::new()],
        reasoning: Vec::new(),
    })]);
    let (tools, _) = RecorderTools::new();
    let (mut session, _) = store();
    let (events, _receiver) = mpsc::channel(16);
    let result = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("Hi".into()),
        events,
        CancellationToken::new(),
        limits(2, None),
    )
    .await;
    assert!(matches!(result, Err(TurnError::Empty)));
    assert_eq!(model.requests.len(), 1);
}

#[tokio::test]
async fn thinking_only_replies_get_two_request_only_completion_nudges() {
    let reasoning = vec![json!({"type": "reasoning", "text": "pondering"})];
    let thinking_only = || {
        Step::reply(ModelReply::Text {
            chunks: Vec::new(),
            reasoning: reasoning.clone(),
        })
    };
    let mut model = ScriptModel::new(vec![
        thinking_only(),
        thinking_only(),
        Step::text("Now answering."),
    ]);
    let (tools, _) = RecorderTools::new();
    let clock = Arc::new(ManualClock::new(1_000.0));
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        policy_with_clock(clock),
    )
    .await;
    assert_eq!(result.unwrap().response, "Now answering.");
    assert_eq!(model.requests.len(), 3);
    for request in &model.requests[1..] {
        assert_eq!(
            request.last(),
            Some(&Message::User {
                content: format!("Hi\n\n{}", prompts::INCOMPLETE_NUDGE)
            })
        );
        assert!(
            !request
                .iter()
                .any(|message| matches!(message, Message::Assistant { .. })),
            "thinking-only attempts are never stored"
        );
    }
    let saved = state.lock().unwrap();
    assert_eq!(saved.rows.len(), 2);
}

#[tokio::test]
async fn post_tool_empty_reply_gets_one_request_only_nudge_then_recovers() {
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({"text": "hi"}),
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::ToolCalls {
            calls: vec![call],
            content: None,
            reasoning: Vec::new(),
        }),
        Step::reply(ModelReply::Text {
            chunks: Vec::new(),
            reasoning: Vec::new(),
        }),
        Step::text("done"),
    ]);
    let (tools, invoked) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(4, None),
        policy_with_clock(Arc::new(ManualClock::new(1_000.0))),
    )
    .await;
    assert_eq!(result.unwrap().response, "done");
    assert_eq!(invoked.lock().unwrap().as_slice(), &["call-1"]);
    assert_eq!(model.requests.len(), 3);
    match model.requests[2].last() {
        Some(Message::Tool { content, .. }) => {
            assert_eq!(
                content,
                &format!("tool-result\n\n{}", prompts::EMPTY_TOOL_NUDGE)
            );
        }
        other => panic!("expected tool tail, got {other:?}"),
    }
    let saved = state.lock().unwrap();
    assert!(matches!(
        saved.rows.last(),
        Some(Message::Assistant { content, .. }) if content == "done"
    ));
}

#[tokio::test]
async fn provider_prompt_pressure_triggers_compaction_even_when_rough_estimate_is_low() {
    let mut rows = Vec::new();
    for index in 0..16 {
        rows.push(Message::User {
            content: format!("question {index}: {}", "detail ".repeat(60)),
        });
        rows.push(Message::Assistant {
            content: format!("answer {index}: {}", "detail ".repeat(60)),
            reasoning: Vec::new(),
        });
    }
    let state = Arc::new(Mutex::new(SessionState {
        rows,
        ..SessionState::default()
    }));
    let mut session = Store {
        id: SessionId::new_interactive(),
        state: Arc::clone(&state),
    };
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({"text": "hi"}),
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::ToolCalls {
            calls: vec![call],
            content: None,
            reasoning: Vec::new(),
        })
        .with_usage(TokenUsage {
            input_tokens: 3_900,
            ..TokenUsage::default()
        }),
        Step::text("fine"),
    ]);
    let (tools, invoked) = RecorderTools::new();
    let (events, _receiver) = mpsc::channel(64);
    let policy = CompactionPolicy {
        context_length: 4_000,
        ..CompactionPolicy::default()
    };
    let result = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("next question".into()),
        events,
        CancellationToken::new(),
        limits(4, Some(policy.clone())),
    )
    .await;
    assert_eq!(result.unwrap().response, "fine");
    assert_eq!(invoked.lock().unwrap().as_slice(), &["call-1"]);
    assert_eq!(model.summaries.len(), 1, "pressure should compact mid-turn");
    let saved = state.lock().unwrap();
    assert!(saved.compaction.is_some());
    let rough = compaction::estimate_messages_tokens(&model.requests[0]);
    assert!(
        rough < policy.threshold_tokens(),
        "fixture rough estimate {rough} must be below the trigger"
    );
}

#[tokio::test]
async fn low_provider_pressure_does_not_trigger_mid_turn_compaction() {
    let mut rows = Vec::new();
    for index in 0..6 {
        rows.push(Message::User {
            content: format!("question {index}"),
        });
        rows.push(Message::Assistant {
            content: format!("answer {index}"),
            reasoning: Vec::new(),
        });
    }
    let state = Arc::new(Mutex::new(SessionState {
        rows,
        ..SessionState::default()
    }));
    let mut session = Store {
        id: SessionId::new_interactive(),
        state: Arc::clone(&state),
    };
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({"text": "hi"}),
    };
    let mut model = ScriptModel::new(vec![
        Step::reply(ModelReply::ToolCalls {
            calls: vec![call],
            content: None,
            reasoning: Vec::new(),
        })
        .with_usage(TokenUsage {
            input_tokens: 100,
            ..TokenUsage::default()
        }),
        Step::text("fine"),
    ]);
    let (tools, _) = RecorderTools::new();
    let (events, _receiver) = mpsc::channel(64);
    let policy = CompactionPolicy {
        context_length: 4_000,
        ..CompactionPolicy::default()
    };
    let result = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("next question".into()),
        events,
        CancellationToken::new(),
        limits(4, Some(policy)),
    )
    .await;
    assert_eq!(result.unwrap().response, "fine");
    assert!(model.summaries.is_empty());
    assert!(state.lock().unwrap().compaction.is_none());
}

#[tokio::test]
async fn truncation_policy_disable_surfaces_a_safe_notice_without_executing_calls() {
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        arguments: json!({}),
    };
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Truncated {
        text: String::new(),
        tool_calls: vec![call],
        reasoning: Vec::new(),
    })]);
    let (tools, invoked) = RecorderTools::new();
    let policy = ReliabilityPolicy {
        truncation: TruncationPolicy {
            enabled: false,
            ..TruncationPolicy::default()
        },
        ..ReliabilityPolicy::legacy()
    };
    let (result, _) = run_policy(&mut model, &tools, limits(2, None), policy).await;
    assert!(
        result
            .unwrap()
            .response
            .contains("cut off before it finished")
    );
    assert!(invoked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_policy_can_be_disabled_independently_of_truncation() {
    let clock = Arc::new(ManualClock::new(0.0));
    let policy = ReliabilityPolicy {
        empty: EmptyResponsePolicy::legacy(),
        clock: clock.clone(),
        ..ReliabilityPolicy::default()
    };
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Text {
        chunks: vec![String::new()],
        reasoning: Vec::new(),
    })]);
    let (tools, _) = RecorderTools::new();
    let (result, _) = run_policy(&mut model, &tools, limits(2, None), policy).await;
    assert!(matches!(result, Err(TurnError::Empty)));
    assert_eq!(model.requests.len(), 1);
    assert!(clock.sleeps().is_empty());
}

#[tokio::test]
async fn reasoning_storage_redaction_masks_unsigned_mirrors_and_keeps_signed_blobs_exact() {
    let secret = "ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
    let thought = format!("I will use the token {secret} to call the API.");
    let signed = json!({"type": "reasoning.text", "text": thought, "signature": "sig-opaque"});
    let encrypted = json!({"type": "reasoning.encrypted", "data": "opaque-blob"});
    let carrier = vec![
        json!({
            "type": "hermes.imported_reasoning",
            "reasoning_content": thought,
            "reasoning_details": [
                {"type": "reasoning.summary", "summary": thought},
                signed.clone(),
                encrypted.clone(),
                {"type": "thinking", "thinking": thought},
            ],
        }),
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": thought}]}),
    ];
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Text {
        chunks: vec!["Answer.".into()],
        reasoning: carrier,
    })]);
    let (tools, _) = RecorderTools::new();
    let redactor: Arc<dyn Fn(&str) -> String + Send + Sync> =
        Arc::new(move |text: &str| text.replace(secret, "[REDACTED]"));
    let policy = ReliabilityPolicy::legacy().with_reasoning_redactor(redactor);
    let (result, state) = run_policy(&mut model, &tools, limits(2, None), policy).await;
    assert_eq!(result.unwrap().response, "Answer.");
    let saved = state.lock().unwrap();
    let Some(Message::Assistant { reasoning, .. }) = saved.rows.last() else {
        panic!("expected stored assistant row");
    };
    let serialized = serde_json::to_string(reasoning).unwrap();
    assert_eq!(serialized.matches(secret).count(), 1, "{serialized}");
    assert_eq!(
        reasoning[0]["reasoning_content"],
        "I will use the token [REDACTED] to call the API."
    );
    let details = reasoning[0]["reasoning_details"].as_array().unwrap();
    assert_eq!(
        details[0]["summary"],
        "I will use the token [REDACTED] to call the API."
    );
    assert_eq!(details[1], signed);
    assert_eq!(details[2], encrypted);
    assert_eq!(
        details[3]["thinking"],
        "I will use the token [REDACTED] to call the API."
    );
    assert_eq!(
        reasoning[1]["summary"][0]["text"],
        "I will use the token [REDACTED] to call the API."
    );
}

#[tokio::test]
async fn reasoning_without_a_redactor_stays_verbatim() {
    let carrier = vec![json!({"type": "thinking", "thinking": "raw thought"})];
    let mut model = ScriptModel::new(vec![Step::reply(ModelReply::Text {
        chunks: vec!["Answer.".into()],
        reasoning: carrier.clone(),
    })]);
    let (tools, _) = RecorderTools::new();
    let (result, state) = run_policy(
        &mut model,
        &tools,
        limits(2, None),
        ReliabilityPolicy::legacy(),
    )
    .await;
    assert_eq!(result.unwrap().response, "Answer.");
    let saved = state.lock().unwrap();
    let Some(Message::Assistant { reasoning, .. }) = saved.rows.last() else {
        panic!("expected stored assistant row");
    };
    assert_eq!(reasoning, &carrier);
}
