#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::compaction::{
    self, Compaction, CompactionGuard, CompactionPolicy, FailureKind, ModelFailure,
};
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
    auxiliary: Vec<(String, hermes_runtime::pricing::UsageRecord)>,
    prompt: Option<String>,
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

    async fn replace_system_prompt(
        &mut self,
        prompt: &str,
    ) -> Result<Option<String>, AdapterError> {
        let mut state = self.1.lock().unwrap();
        Ok(Some(
            state.prompt.replace(prompt.to_owned()).unwrap_or_default(),
        ))
    }

    async fn compaction_guard(&self) -> Result<Option<CompactionGuard>, AdapterError> {
        Ok(self.1.lock().unwrap().guard.clone())
    }

    async fn save_compaction_guard(&mut self, guard: &CompactionGuard) -> Result<(), AdapterError> {
        self.1.lock().unwrap().guard = Some(guard.clone());
        Ok(())
    }

    async fn record_auxiliary_usage(
        &mut self,
        task: &str,
        usage: &hermes_runtime::pricing::UsageRecord,
    ) -> Result<(), AdapterError> {
        self.1
            .lock()
            .unwrap()
            .auxiliary
            .push((task.to_owned(), usage.clone()));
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

/// Scripted model: records every request and returns the queued summary or reply.
struct Script {
    summary: Option<Result<String, String>>,
    reply: Option<ModelReply>,
    requests: Vec<Vec<Value>>,
    views: Vec<Vec<Message>>,
    usage: Option<TokenUsage>,
    summary_usage: Option<TokenUsage>,
    swaps: Vec<(String, String)>,
    /// Scripted summary outcomes consumed before `summary`.
    queue: VecDeque<Result<(String, Option<TokenUsage>), AdapterError>>,
    routes: Vec<SummaryRoute>,
    distinct: bool,
}

impl Script {
    fn new(summary: Option<Result<String, String>>, reply: ModelReply) -> Self {
        Self {
            summary,
            reply: Some(reply),
            requests: Vec::new(),
            views: Vec::new(),
            usage: None,
            summary_usage: None,
            swaps: Vec::new(),
            queue: VecDeque::new(),
            routes: Vec::new(),
            distinct: false,
        }
    }

    /// A model whose summary calls follow `outcomes`, with a distinct summary model or not.
    fn queued(
        outcomes: Vec<Result<(String, Option<TokenUsage>), AdapterError>>,
        distinct: bool,
    ) -> Self {
        Self {
            queue: outcomes.into(),
            distinct,
            ..Self::new(None, text("fine"))
        }
    }
}

#[async_trait]
impl Model for Script {
    fn replace_system_prompt(&mut self, previous: &str, rebuilt: &str) {
        self.swaps.push((previous.to_owned(), rebuilt.to_owned()));
    }

    async fn reply(
        &mut self,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.views.push(messages.to_vec());
        if let Some(usage) = self.usage {
            output.report_usage(usage).await.unwrap();
        }
        Ok(self.reply.take().expect("unexpected model request"))
    }

    async fn summarize(&mut self, messages: &[Value]) -> Result<String, AdapterError> {
        self.requests.push(messages.to_vec());
        self.summary
            .take()
            .expect("unexpected summary request")
            .map_err(|error| io::Error::other(error).into())
    }

    async fn summarize_counted(
        &mut self,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        let usage = self.summary_usage;
        Ok((self.summarize(messages).await?, usage))
    }

    fn has_distinct_summary_model(&self) -> bool {
        self.distinct
    }

    async fn summarize_counted_on(
        &mut self,
        route: SummaryRoute,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        self.routes.push(route);
        if let Some(next) = self.queue.pop_front() {
            self.requests.push(messages.to_vec());
            return next;
        }
        self.summarize_counted(messages).await
    }
}

struct NoTools;

#[async_trait]
impl ToolDispatcher for NoTools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Blocked("no tools".into()))
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        unreachable!()
    }
}

/// Tools that rebuild the system prompt at a compaction boundary.
struct Rebuilding(Option<&'static str>);

#[async_trait]
impl ToolDispatcher for Rebuilding {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Blocked("no tools".into()))
    }

    fn rebuild_system_prompt(&self) -> Option<String> {
        self.0.map(str::to_owned)
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        unreachable!()
    }
}

async fn turn_with_tools(
    store: &mut Store,
    model: &mut Script,
    tools: &Rebuilding,
    policy: Option<CompactionPolicy>,
) {
    let (sender, mut receiver) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    run_turn(
        store,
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
    .unwrap();
    drain.await.unwrap();
}

fn policy() -> CompactionPolicy {
    // Trigger at 3,400 tokens, about 13,600 characters.
    CompactionPolicy {
        context_length: 4_000,
        ..CompactionPolicy::default()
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

fn tool_call(id: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: "lookup".to_owned(),
        arguments: json!({"query": id}),
    }
}

/// A finished conversation of paired turns, with one tool batch in the middle.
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
        content: long("question 4"),
    });
    rows.push(Message::AssistantToolCalls {
        calls: vec![tool_call("call_a"), tool_call("call_b")],
        content: Some("checking".into()),
        reasoning: Vec::new(),
    });
    for id in ["call_a", "call_b"] {
        rows.push(Message::Tool {
            tool_call_id: id.to_owned(),
            content: format!("result for {id}"),
            effect_disposition: None,
        });
    }
    rows.push(Message::Assistant {
        content: long("answer 4"),
        reasoning: Vec::new(),
    });
    rows
}

async fn turn(
    store: &mut Store,
    model: &mut Script,
    input: &str,
    policy: Option<CompactionPolicy>,
) -> Result<String, hermes_runtime::TurnError> {
    let (sender, mut receiver) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let result = run_turn(
        store,
        model,
        &NoTools,
        TurnInput::New(input.to_owned()),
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

fn store(rows: Vec<Message>) -> (Store, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State {
        rows,
        compaction: None,
        guard: None,
        auxiliary: Vec::new(),
        prompt: None,
    }));
    (
        Store(SessionId::new_interactive(), Arc::clone(&state)),
        state,
    )
}

fn carries_summary(message: &Message) -> bool {
    match message {
        Message::User { content }
        | Message::Assistant { content, .. }
        | Message::Tool { content, .. } => content.contains("BODY"),
        Message::AssistantToolCalls { content, .. } => content
            .as_deref()
            .is_some_and(|content| content.contains("BODY")),
    }
}

fn assert_paired(view: &[Message]) {
    for (index, message) in view.iter().enumerate() {
        if let Message::Tool { tool_call_id, .. } = message {
            let call = view[..index]
                .iter()
                .rev()
                .find_map(|earlier| match earlier {
                    Message::AssistantToolCalls { calls, .. } => Some(calls),
                    _ => None,
                });
            assert!(
                call.is_some_and(|calls| calls.iter().any(|call| &call.id == tool_call_id)),
                "tool result {tool_call_id} lost its call"
            );
        }
        if let Message::AssistantToolCalls { calls, .. } = message {
            let answered = calls.iter().all(|call| {
                view[index + 1..].iter().any(
                    |later| matches!(later, Message::Tool { tool_call_id, .. } if tool_call_id == &call.id),
                )
            });
            // Only the last assistant row may still await results.
            assert!(answered || index + 1 == view.len() - 1, "unanswered call");
        }
    }
}

#[tokio::test]
async fn long_history_is_summarized_before_the_model_call_and_rows_stay_stored() {
    let rows = history();
    let (mut session, state) = store(rows.clone());
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    let reply = turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(reply, "fine");

    assert_eq!(model.requests.len(), 1);
    let request = &model.requests[0];
    assert_eq!(request[0]["role"], "system");
    assert!(
        request[0]["content"]
            .as_str()
            .unwrap()
            .contains("## Historical Task Snapshot")
    );
    assert_eq!(request.last().unwrap()["role"], "user");
    assert!(
        request.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .starts_with("TURNS TO SUMMARIZE:")
    );

    let view = &model.views[0];
    assert!(view.len() < rows.len() + 1, "history must shrink");
    let summaries: Vec<_> = view
        .iter()
        .filter(|message| carries_summary(message))
        .collect();
    assert_eq!(summaries.len(), 1, "exactly one handoff row");
    let carrier = format!("{:?}", summaries[0]);
    assert!(carrier.contains("REFERENCE ONLY") && carrier.contains("END OF CONTEXT SUMMARY"));
    // Head is protected; the active request and its reply stay at the end.
    assert_eq!(view[0], rows[0]);
    assert!(matches!(view.last(), Some(Message::User { content }) if content == "next question"));
    assert_paired(view);

    let stored = state.lock().unwrap();
    assert_eq!(
        stored.rows.len(),
        rows.len() + 2,
        "no stored row is removed"
    );
    assert_eq!(&stored.rows[..rows.len()], &rows[..]);
    let saved = stored.compaction.as_ref().expect("compaction is saved");
    assert_eq!(saved.covered, rows.len() + 1);
}

#[tokio::test]
async fn compaction_archives_pruned_tool_results_under_the_profile() {
    let root = std::env::temp_dir().join(format!(
        "hermes-runtime-compaction-archive-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let body = "ARCHIVED_TOOL_BODY ".repeat(80);
    let mut rows = vec![
        Message::User {
            content: "start".into(),
        },
        Message::Assistant {
            content: "ok".into(),
            reasoning: Vec::new(),
        },
        Message::AssistantToolCalls {
            calls: vec![ToolCall {
                id: "call-a".into(),
                name: "lookup".into(),
                arguments: json!({"query": "archive"}),
            }],
            content: None,
            reasoning: Vec::new(),
        },
        Message::Tool {
            tool_call_id: "call-a".into(),
            content: body.clone(),
            effect_disposition: None,
        },
    ];
    for index in 0..6 {
        rows.push(Message::User {
            content: long(&format!("question {index}")),
        });
        rows.push(Message::Assistant {
            content: long(&format!("answer {index}")),
            reasoning: Vec::new(),
        });
    }
    let mut policy = policy();
    policy.archive_root = Some(root.clone());
    let (mut session, state) = store(rows);
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy))
        .await
        .unwrap();
    let archived: Vec<_> = std::fs::read_dir(root.join("cache/pruned"))
        .expect("archive directory")
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(!archived.is_empty(), "no archive written");
    let bodies: Vec<String> = archived
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    assert!(bodies.iter().any(|content| content == &body));
    let saved = state.lock().unwrap().compaction.clone().unwrap();
    let replacement = format!("{saved:?}");
    assert!(replacement.contains("cache/pruned/"), "{replacement}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn resume_reads_the_compacted_history_without_summarizing_again() {
    let (mut session, state) = store(history());
    let mut first = Script::new(Some(Ok("SUMMARY BODY".into())), text("one"));
    turn(&mut session, &mut first, "next question", Some(policy()))
        .await
        .unwrap();
    let saved = state.lock().unwrap().compaction.clone().unwrap();

    let mut second = Script::new(None, text("two"));
    turn(&mut session, &mut second, "short follow-up", Some(policy()))
        .await
        .unwrap();
    assert!(second.requests.is_empty());
    let mut expected = saved.messages.clone();
    expected.push(Message::Assistant {
        content: "one".into(),
        reasoning: Vec::new(),
    });
    expected.push(Message::User {
        content: "short follow-up".into(),
    });
    assert_eq!(second.views[0], expected);
    // The stored transcript still holds every row.
    assert_eq!(state.lock().unwrap().rows.len(), history().len() + 4);
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn with_guard(state: &Arc<Mutex<State>>, guard: CompactionGuard) {
    state.lock().unwrap().guard = Some(guard);
}

fn saved_guard(state: &Arc<Mutex<State>>) -> CompactionGuard {
    state.lock().unwrap().guard.clone().expect("guard saved")
}

#[tokio::test]
async fn failed_summary_inserts_the_deterministic_fallback_and_arms_the_cooldown() {
    let rows = history();
    let (mut session, state) = store(rows.clone());
    let mut model = Script::new(Some(Err("model refused".into())), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.requests.len(), 1);
    let view = &model.views[0];
    assert!(view.len() < rows.len() + 1, "history shrinks");
    let carrier = view
        .iter()
        .map(|message| format!("{message:?}"))
        .find(|text| text.contains("REFERENCE ONLY"))
        .expect("handoff row");
    assert!(carrier.contains("deterministic fallback"), "{carrier}");
    assert!(carrier.contains("Summary failure reason: model refused."));
    assert!(carrier.contains("User asked: "));
    assert!(carrier.contains("## Last Dropped Turns"));
    assert_paired(view);
    let stored = state.lock().unwrap();
    assert_eq!(
        stored.rows.len(),
        rows.len() + 2,
        "no stored row is removed"
    );
    assert!(stored.compaction.is_some());
    drop(stored);
    let guard = saved_guard(&state);
    assert!(guard.cooldown_until > now() + 30.0);
    assert_eq!(guard.cooldown_error.as_deref(), Some("model refused"));
    assert_eq!(guard.fallback_streak, 1);
    assert!(guard.verify_pending);
    assert_eq!(guard.ineffective_count, 0);
}

#[tokio::test]
async fn abort_on_summary_failure_keeps_the_history_unchanged() {
    let (mut session, state) = store(history());
    let mut model = Script::new(Some(Err("model refused".into())), text("fine"));
    let aborting = CompactionPolicy {
        abort_on_summary_failure: true,
        ..policy()
    };
    turn(&mut session, &mut model, "next question", Some(aborting))
        .await
        .unwrap();
    assert_eq!(model.views[0].len(), history().len() + 1);
    assert!(state.lock().unwrap().compaction.is_none());
    assert!(saved_guard(&state).cooldown_until > now());
}

#[tokio::test]
async fn terminal_failures_and_empty_summaries_preserve_the_session() {
    for error in [
        Err("connection closed by peer".to_owned()),
        Ok("  ".to_owned()),
    ] {
        let (mut session, state) = store(history());
        let mut model = Script::new(Some(error), text("fine"));
        turn(&mut session, &mut model, "next question", Some(policy()))
            .await
            .unwrap();
        assert_eq!(model.views[0].len(), history().len() + 1);
        assert!(state.lock().unwrap().compaction.is_none());
        let guard = saved_guard(&state);
        assert!(guard.cooldown_until > now());
        assert_eq!(guard.fallback_streak, 0);
    }
}

#[tokio::test]
async fn a_live_cooldown_skips_the_summary_request() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            cooldown_until: now() + 120.0,
            cooldown_error: Some("model refused".into()),
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert!(model.requests.is_empty());
    assert_eq!(model.views[0].len(), history().len() + 1);
}

#[tokio::test]
async fn an_expired_cooldown_allows_summarizing_and_success_clears_it() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            cooldown_until: now() - 1.0,
            timeout_failures: 2,
            fallback_streak: 3,
            fallback_probe_at: now() - 1.0,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.requests.len(), 1);
    let guard = saved_guard(&state);
    assert_eq!(guard.cooldown_until, 0.0);
    assert_eq!(guard.timeout_failures, 0);
    assert_eq!(guard.fallback_streak, 0);
}

#[tokio::test]
async fn a_tripped_breaker_blocks_until_the_recovery_probe() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            ineffective_count: 2,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert!(model.requests.is_empty(), "blocked while tripped");
    let guard = saved_guard(&state);
    assert_eq!(guard.ineffective_count, 2);
    assert!(
        guard.recovery_deadline > now() + 200.0,
        "window armed durably"
    );

    // Once the stored deadline has passed, one probe runs with the count lowered to one strike.
    with_guard(
        &state,
        CompactionGuard {
            ineffective_count: 2,
            recovery_deadline: now() - 1.0,
            ..CompactionGuard::default()
        },
    );
    let mut probe = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut probe, "again", Some(policy()))
        .await
        .unwrap();
    assert_eq!(probe.requests.len(), 1);
    let guard = saved_guard(&state);
    assert_eq!(guard.ineffective_count, 1);
    assert_eq!(guard.recovery_deadline, 0.0);
}

#[tokio::test]
async fn real_prompt_usage_judges_the_compaction() {
    let threshold = policy().threshold_tokens();
    // Still over the trigger after compaction: one strike.
    let (mut session, state) = store(history());
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    model.usage = Some(TokenUsage {
        input_tokens: threshold + 1,
        ..TokenUsage::default()
    });
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    let guard = saved_guard(&state);
    assert_eq!(guard.ineffective_count, 1);
    assert!(!guard.verify_pending);

    // A real reading under the trigger clears the strikes.
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            ineffective_count: 1,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    model.usage = Some(TokenUsage {
        input_tokens: 100,
        cache_read_tokens: 50,
        ..TokenUsage::default()
    });
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(saved_guard(&state).ineffective_count, 0);
}

#[tokio::test]
async fn a_compaction_that_would_not_shrink_the_transcript_is_rejected() {
    let (mut session, state) = store(history());
    let huge = format!("SUMMARY BODY {}", "x".repeat(80_000));
    let mut model = Script::new(Some(Ok(huge)), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(
        model.views[0].len(),
        history().len() + 1,
        "history unchanged"
    );
    assert!(state.lock().unwrap().compaction.is_none());
    let guard = saved_guard(&state);
    assert_eq!(guard.ineffective_count, 1);
    assert!(!guard.verify_pending);
}

#[tokio::test]
async fn short_history_and_missing_policy_never_summarize() {
    let (mut session, _) = store(history()[..4].to_vec());
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "hello", Some(policy()))
        .await
        .unwrap();
    let (mut session, _) = store(history());
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "hello", None).await.unwrap();
    let disabled = CompactionPolicy {
        enabled: false,
        ..policy()
    };
    let (mut session, _) = store(history());
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "hello", Some(disabled))
        .await
        .unwrap();
}

#[test]
fn trigger_uses_the_pinned_threshold_arithmetic() {
    let with = |context_length, threshold_percent, max_tokens, cap| CompactionPolicy {
        context_length,
        threshold_percent,
        max_tokens,
        threshold_tokens_cap: cap,
        ..CompactionPolicy::default()
    };
    // Small windows floor the ratio at 0.75, then the 64K minimum is capped at 85% of the window.
    assert_eq!(with(20_000, 0.50, None, None).threshold_tokens(), 17_000);
    assert_eq!(with(128_000, 0.50, None, None).threshold_tokens(), 96_000);
    assert_eq!(
        with(1_000_000, 0.50, None, None).threshold_tokens(),
        500_000
    );
    assert_eq!(
        with(32_000, 0.50, Some(8_000), None).threshold_tokens(),
        20_400
    );
    assert_eq!(
        with(128_000, 0.50, None, Some(9_000)).threshold_tokens(),
        9_000
    );
    assert_eq!(compaction::estimate_tokens_rough("abcde"), 2);
    assert_eq!(compaction::estimate_tokens_rough("你好"), 2);
    assert_eq!(compaction::estimate_tokens_rough("é"), 1);
}

#[test]
fn protected_tool_group_is_never_split() {
    let mut rows = history();
    // Make the tail budget land inside the tool batch.
    rows.push(Message::User {
        content: long("question 5"),
    });
    let window = compaction::plan_window(&rows, &policy()).expect("window");
    let compacted = compaction::assemble(&rows, &window, "BODY");
    assert_paired(&compacted);
    assert!(compacted.iter().any(carries_summary));
}

#[tokio::test]
async fn compaction_summary_usage_is_recorded_as_auxiliary_compression_usage() {
    let (mut session, state) = store(history());
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    model.summary_usage = Some(TokenUsage {
        input_tokens: 300,
        output_tokens: 40,
        ..TokenUsage::default()
    });
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.auxiliary.len(), 1);
    assert_eq!(state.auxiliary[0].0, "compression");
    assert_eq!(state.auxiliary[0].1.usage.input_tokens, 300);
    assert_eq!(state.auxiliary[0].1.usage.output_tokens, 40);
}

#[tokio::test]
async fn compaction_rebuilds_and_persists_the_system_prompt_for_the_model() {
    let (mut session, state) = store(history());
    state.lock().unwrap().prompt = Some("OLD PROMPT".into());
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    let tools = Rebuilding(Some("NEW PROMPT"));
    turn_with_tools(&mut session, &mut model, &tools, Some(policy())).await;
    assert!(state.lock().unwrap().compaction.is_some());
    assert_eq!(state.lock().unwrap().prompt.as_deref(), Some("NEW PROMPT"));
    assert_eq!(
        model.swaps,
        [("OLD PROMPT".to_owned(), "NEW PROMPT".to_owned())]
    );
}

#[tokio::test]
async fn an_unchanged_rebuilt_prompt_leaves_the_model_alone() {
    let (mut session, state) = store(history());
    state.lock().unwrap().prompt = Some("SAME".into());
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    let tools = Rebuilding(Some("SAME"));
    turn_with_tools(&mut session, &mut model, &tools, Some(policy())).await;
    assert!(model.swaps.is_empty());
    assert_eq!(state.lock().unwrap().prompt.as_deref(), Some("SAME"));
}

#[tokio::test]
async fn no_compaction_means_no_prompt_rebuild() {
    let (mut session, state) = store(history());
    state.lock().unwrap().prompt = Some("OLD PROMPT".into());
    let mut model = Script::new(None, text("fine"));
    let tools = Rebuilding(Some("NEW PROMPT"));
    turn_with_tools(&mut session, &mut model, &tools, None).await;
    assert_eq!(state.lock().unwrap().prompt.as_deref(), Some("OLD PROMPT"));
    assert!(model.swaps.is_empty());
}

fn failure(kind: FailureKind, status: Option<u16>, text: &str) -> AdapterError {
    let mut failure = ModelFailure::new(kind, text);
    failure.status = status;
    failure.into()
}

fn summary_ok(text: &str) -> Result<(String, Option<TokenUsage>), AdapterError> {
    Ok((text.to_owned(), None))
}

async fn failed_summary_turn(
    error: AdapterError,
    policy: CompactionPolicy,
) -> (Arc<Mutex<State>>, Script) {
    let (mut session, state) = store(history());
    let mut model = Script::queued(vec![Err(error)], false);
    model.reply = Some(text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy))
        .await
        .unwrap();
    (state, model)
}

#[tokio::test]
async fn typed_statuses_classify_without_reading_the_message() {
    // Access and quota statuses abort; the text says nothing about them.
    for status in [401, 402, 403] {
        let (state, _) = failed_summary_turn(
            failure(FailureKind::Http, Some(status), "request rejected"),
            policy(),
        )
        .await;
        assert!(state.lock().unwrap().compaction.is_none(), "{status}");
        assert_eq!(saved_guard(&state).fallback_streak, 0, "{status}");
    }
    // 429 and 502/504 walk the timeout ladder and fall back, even with quota wording.
    for status in [408, 429, 502, 504] {
        let (state, _) = failed_summary_turn(
            failure(
                FailureKind::Http,
                Some(status),
                if status == 429 {
                    "quota exceeded for this key"
                } else {
                    "slow upstream"
                },
            ),
            policy(),
        )
        .await;
        let guard = saved_guard(&state);
        assert!(state.lock().unwrap().compaction.is_some(), "{status}");
        assert_eq!(guard.timeout_failures, 1, "{status}");
        assert!(guard.cooldown_until - now() <= 60.0, "{status}");
    }
    // A plain server error is not terminal.
    let (state, _) =
        failed_summary_turn(failure(FailureKind::Http, Some(500), "boom"), policy()).await;
    assert!(state.lock().unwrap().compaction.is_some());
    // 503 is an overload: the first strike aborts, like upstream's `overloaded` verdict.
    let (state, _) = failed_summary_turn(
        failure(FailureKind::Http, Some(503), "unavailable"),
        policy(),
    )
    .await;
    assert!(state.lock().unwrap().compaction.is_none());
    assert_eq!(saved_guard(&state).overload_aborts, 1);
}

#[tokio::test]
async fn typed_kinds_classify_without_reading_the_message() {
    for kind in [
        FailureKind::Connection,
        FailureKind::Certificate,
        FailureKind::Truncated,
        FailureKind::Empty,
        FailureKind::Refusal,
    ] {
        let (state, _) = failed_summary_turn(failure(kind, None, "opaque"), policy()).await;
        assert!(state.lock().unwrap().compaction.is_none(), "{kind:?}");
    }
    for kind in [FailureKind::Timeout, FailureKind::InvalidJson] {
        let (state, _) = failed_summary_turn(failure(kind, None, "opaque"), policy()).await;
        assert!(state.lock().unwrap().compaction.is_some(), "{kind:?}");
    }
    let (state, _) =
        failed_summary_turn(failure(FailureKind::NoProvider, None, "x"), policy()).await;
    assert!(state.lock().unwrap().compaction.is_some());
    assert!(saved_guard(&state).cooldown_until - now() > 500.0);
}

#[tokio::test]
async fn a_failed_distinct_summary_model_retries_once_on_the_main_model() {
    let (mut session, state) = store(history());
    let mut model = Script::queued(
        vec![
            Err(failure(FailureKind::Http, Some(500), "aux down")),
            summary_ok("SUMMARY BODY"),
        ],
        true,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.routes, [SummaryRoute::Configured, SummaryRoute::Main]);
    assert_eq!(model.requests[0], model.requests[1]);
    assert!(model.views[0].iter().any(carries_summary));
    let guard = saved_guard(&state);
    assert_eq!(guard.cooldown_until, 0.0);
    assert_eq!(guard.fallback_streak, 0);
}

#[tokio::test]
async fn the_main_model_retry_clears_the_aux_failure_state_and_keeps_an_access_verdict() {
    // The aux 401 is terminal even if the main model then fails with something benign.
    let (mut session, state) = store(history());
    let mut model = Script::queued(
        vec![
            Err(failure(FailureKind::Http, Some(401), "aux key")),
            Err(failure(FailureKind::Http, Some(500), "main down")),
        ],
        true,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.routes.len(), 2);
    assert!(state.lock().unwrap().compaction.is_none());
    assert_eq!(
        saved_guard(&state).cooldown_error.as_deref(),
        Some("main down")
    );

    // Without a benign-looking main failure the fallback applies, and the cooldown comes from
    // the main attempt only (the aux timeout rung was cleared).
    let (mut session, state) = store(history());
    let mut model = Script::queued(
        vec![
            Err(failure(FailureKind::Timeout, None, "aux timed out")),
            Err(failure(FailureKind::Timeout, None, "main timed out")),
        ],
        true,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    let guard = saved_guard(&state);
    assert_eq!(guard.timeout_failures, 1);
    assert!(state.lock().unwrap().compaction.is_some());
    assert_eq!(guard.fallback_streak, 1);
}

#[tokio::test]
async fn no_provider_and_a_single_route_skip_the_main_model_retry() {
    let (mut session, _) = store(history());
    let mut model = Script::queued(
        vec![Err(failure(FailureKind::NoProvider, None, "no provider"))],
        true,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.routes, [SummaryRoute::Configured]);

    let (mut session, _) = store(history());
    let mut model = Script::queued(
        vec![Err(failure(FailureKind::Http, Some(500), "down"))],
        false,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.routes, [SummaryRoute::Configured]);
}

#[tokio::test]
async fn structural_no_op_backs_off_until_the_transcript_grows() {
    let short: Vec<Message> = history().into_iter().take(4).collect();
    let (mut session, state) = store(short);
    let mut model = Script::new(None, text("fine"));
    // Enough text to cross the trigger, but too few messages to hold a window.
    let tiny = CompactionPolicy {
        context_length: 400,
        ..policy()
    };
    turn(
        &mut session,
        &mut model,
        "next question",
        Some(tiny.clone()),
    )
    .await
    .unwrap();
    let guard = saved_guard(&state);
    assert!(guard.structural_backoff_until - now() > 290.0);
    assert_eq!(guard.structural_len, 5);
    assert_eq!(guard.ineffective_count, 0);

    // Same shape, next turn: skipped without even planning, and the verdict survives.
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "again", Some(tiny.clone()))
        .await
        .unwrap();
    assert!(model.requests.is_empty());
}

#[tokio::test]
async fn a_grown_transcript_lifts_the_structural_backoff() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            structural_backoff_until: now() + 200.0,
            structural_len: 3,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.requests.len(), 1);
    assert_eq!(saved_guard(&state).structural_backoff_until, 0.0);

    // An unchanged length keeps the backoff.
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            structural_backoff_until: now() + 200.0,
            structural_len: 500,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert!(model.requests.is_empty());
}

#[tokio::test]
async fn two_fallbacks_in_a_row_bench_the_summary_model_until_the_probe() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            fallback_streak: 2,
            ..CompactionGuard::default()
        },
    );
    // No summary is scripted: a call would panic. The skip compacts deterministically.
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert!(model.requests.is_empty());
    assert!(state.lock().unwrap().compaction.is_some());
    let guard = saved_guard(&state);
    // Streak-neutral, the probe window is armed, and the real-usage verdict is.
    assert_eq!(guard.fallback_streak, 2);
    assert!(guard.fallback_probe_at - now() > 290.0);
    assert!(guard.verify_pending);
    let view = &model.views[0];
    let carrier = view
        .iter()
        .map(|message| format!("{message:?}"))
        .find(|text| text.contains("REFERENCE ONLY"))
        .expect("handoff row");
    assert!(carrier.contains("deterministic fallback"), "{carrier}");
    assert!(!carrier.contains("Summary failure reason"), "{carrier}");
}

#[tokio::test]
async fn a_streak_skip_ignores_abort_on_summary_failure_and_a_due_probe_calls_the_model() {
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            fallback_streak: 2,
            ..CompactionGuard::default()
        },
    );
    let aborting = CompactionPolicy {
        abort_on_summary_failure: true,
        ..policy()
    };
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, "next question", Some(aborting))
        .await
        .unwrap();
    assert!(state.lock().unwrap().compaction.is_some());

    // The probe is due: the real summary is requested again and a healthy one resets the streak.
    let (mut session, state) = store(history());
    with_guard(
        &state,
        CompactionGuard {
            fallback_streak: 2,
            fallback_probe_at: now() - 1.0,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(model.requests.len(), 1);
    let guard = saved_guard(&state);
    assert_eq!(guard.fallback_streak, 0);
    assert_eq!(guard.fallback_probe_at, 0.0);
}

#[tokio::test]
async fn a_small_middle_after_an_ineffective_strike_skips_the_summary_call() {
    // A 40K window triggers at 30,000 tokens; the middle is a few thousand characters.
    let wide = CompactionPolicy {
        context_length: 40_000,
        ..CompactionPolicy::default()
    };
    let rows: Vec<Message> = (0..16)
        .map(|index| {
            let content = format!("{index}: {}", "alpha beta gamma delta ".repeat(45));
            if index % 2 == 0 {
                Message::User { content }
            } else {
                Message::Assistant {
                    content,
                    reasoning: Vec::new(),
                }
            }
        })
        .collect();
    let big = "lorem ipsum dolor ".repeat(8_000);
    let mut planned = rows.clone();
    planned.push(Message::User {
        content: big.clone(),
    });
    let window = compaction::plan_window(&planned, &wide).unwrap();
    let middle = compaction::estimate_messages_tokens(&window.turns);
    assert!(middle < wide.threshold_tokens() / 10, "{middle}");

    // One ineffectiveness strike plus a small middle: no summary call, deterministic fallback.
    let (mut session, state) = store(rows.clone());
    with_guard(
        &state,
        CompactionGuard {
            ineffective_count: 1,
            ..CompactionGuard::default()
        },
    );
    let mut model = Script::new(None, text("fine"));
    turn(&mut session, &mut model, &big, Some(wide.clone()))
        .await
        .unwrap();
    assert!(model.requests.is_empty());
    assert!(state.lock().unwrap().compaction.is_some());
    let guard = saved_guard(&state);
    // Streak-neutral, with the real-usage verdict armed.
    assert_eq!(guard.fallback_streak, 0);
    assert!(guard.verify_pending);

    // Without the strike the same transcript asks the summary model.
    let (mut session, state) = store(rows);
    let mut model = Script::new(Some(Ok("SUMMARY BODY".into())), text("fine"));
    turn(&mut session, &mut model, &big, Some(wide))
        .await
        .unwrap();
    assert_eq!(model.requests.len(), 1);
    assert!(state.lock().unwrap().compaction.is_some());
}

#[tokio::test]
async fn a_failure_after_a_response_still_records_the_summary_usage() {
    let usage = TokenUsage {
        input_tokens: 900,
        output_tokens: 40,
        ..TokenUsage::default()
    };
    for error in [
        ModelFailure::new(FailureKind::Empty, "summary response was empty"),
        ModelFailure::new(FailureKind::Truncated, "finish_reason=length"),
        ModelFailure::new(FailureKind::Refusal, "refusal content"),
    ] {
        let (mut session, state) = store(history());
        let mut model = Script::queued(vec![Err(error.with_usage(Some(usage)).into())], false);
        turn(&mut session, &mut model, "next question", Some(policy()))
            .await
            .unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.auxiliary.len(), 1);
        assert_eq!(state.auxiliary[0].0, "compression");
        assert_eq!(state.auxiliary[0].1.usage.input_tokens, 900);
    }
    // A failure with no response (a transport error) records nothing.
    let (mut session, state) = store(history());
    let mut model = Script::queued(
        vec![Err(failure(FailureKind::Connection, None, "reset"))],
        false,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert!(state.lock().unwrap().auxiliary.is_empty());
}

#[tokio::test]
async fn both_attempts_of_a_main_model_retry_record_their_usage() {
    let usage = TokenUsage {
        input_tokens: 10,
        ..TokenUsage::default()
    };
    let (mut session, state) = store(history());
    let mut model = Script::queued(
        vec![
            Err(ModelFailure::new(FailureKind::Empty, "empty")
                .with_usage(Some(usage))
                .into()),
            Ok(("SUMMARY BODY".to_owned(), Some(usage))),
        ],
        true,
    );
    turn(&mut session, &mut model, "next question", Some(policy()))
        .await
        .unwrap();
    assert_eq!(state.lock().unwrap().auxiliary.len(), 2);
}
