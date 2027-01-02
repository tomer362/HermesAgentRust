#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::compaction::CompactionPolicy;
use hermes_runtime::subagent::{
    ChildAgent, ChildRequest, DelegationLimits, SubagentHost, SubagentRole, SubagentTask,
    run_delegation,
};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation,
};
use serde_json::{Value, json};
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;

enum Action {
    Reply(ModelReply),
    Delay(Duration, ModelReply),
    Barrier(Arc<Barrier>, ModelReply),
}

struct ScriptModel {
    steps: VecDeque<Action>,
    repeat: Option<ModelReply>,
    calls: Arc<AtomicUsize>,
}

impl ScriptModel {
    fn new(steps: Vec<Action>) -> Self {
        Self {
            steps: steps.into(),
            repeat: None,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl Model for ScriptModel {
    async fn reply(
        &mut self,
        _messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let action = self
            .steps
            .pop_front()
            .or_else(|| self.repeat.clone().map(Action::Reply))
            .ok_or_else(|| std::io::Error::other("script ran out of replies"))?;
        match action {
            Action::Reply(reply) => Ok(reply),
            Action::Delay(duration, reply) => {
                tokio::time::sleep(duration).await;
                Ok(reply)
            }
            Action::Barrier(barrier, reply) => {
                barrier.wait().await;
                Ok(reply)
            }
        }
    }
}

struct EchoTools {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolDispatcher for EchoTools {
    fn prepare(&self, _call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Approved
    }

    async fn invoke(&self, call: &ToolCall, _history: &[Message]) -> Result<String, AdapterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(call
            .arguments
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }
}

struct MemorySession {
    messages: Vec<Message>,
}

impl MemorySession {
    fn new() -> Self {
        Self {
            messages: Vec::new(),
        }
    }
}

#[async_trait]
impl Session for MemorySession {
    fn id(&self) -> &SessionId {
        static ID: std::sync::OnceLock<SessionId> = std::sync::OnceLock::new();
        ID.get_or_init(|| SessionId::try_from("child-session".to_owned()).unwrap())
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.messages.clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.messages.extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _call_id: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.messages.push(result.clone());
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct RequestSnapshot {
    task_index: usize,
    depth: u32,
    role: SubagentRole,
    goal: String,
    system_prompt: String,
    context: Option<String>,
    images: Vec<String>,
    max_iterations: usize,
    parent_session_id: Option<String>,
}

type SpawnFn = Arc<dyn Fn(&ChildRequest) -> Result<ChildAgent, AdapterError> + Send + Sync>;

struct StubHost {
    limits: DelegationLimits,
    depth: u32,
    workspace: Option<String>,
    spawn_fn: SpawnFn,
    requests: Arc<Mutex<Vec<RequestSnapshot>>>,
    spill: Option<String>,
    hook_events: Arc<Mutex<Vec<(String, Value)>>>,
}

impl StubHost {
    fn new(limits: DelegationLimits, depth: u32, spawn_fn: SpawnFn) -> Self {
        Self {
            limits,
            depth,
            workspace: Some("/workspace".to_owned()),
            spawn_fn,
            requests: Arc::new(Mutex::new(Vec::new())),
            spill: None,
            hook_events: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl SubagentHost for StubHost {
    fn limits(&self) -> DelegationLimits {
        self.limits.clone()
    }

    fn depth(&self) -> u32 {
        self.depth
    }

    fn parent_session_id(&self) -> Option<String> {
        Some("parent-session".to_owned())
    }

    fn parent_model(&self) -> Option<String> {
        Some("parent-model".to_owned())
    }

    fn workspace_path(&self) -> Option<String> {
        self.workspace.clone()
    }

    fn child_compaction(&self) -> Option<CompactionPolicy> {
        None
    }

    fn spill_summary(&self, _task_index: usize, _summary: &str) -> Option<String> {
        self.spill.clone()
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hook_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.to_owned(), payload));
        Vec::new()
    }

    fn parent_turn_id(&self) -> String {
        "turn-1".to_owned()
    }

    fn parent_subagent_id(&self) -> String {
        "parent-sa".to_owned()
    }

    async fn spawn(&self, request: ChildRequest) -> Result<ChildAgent, AdapterError> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RequestSnapshot {
                task_index: request.task_index,
                depth: request.depth,
                role: request.role,
                goal: request.goal.clone(),
                system_prompt: request.system_prompt.clone(),
                context: request.context.clone(),
                images: request.images.clone(),
                max_iterations: request.max_iterations,
                parent_session_id: request.parent_session_id.clone(),
            });
        (self.spawn_fn)(&request)
    }
}

fn task(goal: &str) -> SubagentTask {
    SubagentTask {
        goal: goal.to_owned(),
        context: None,
        output_schema: None,
        images: Vec::new(),
        group: None,
    }
}

fn text(value: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![value.to_owned()],
        reasoning: Vec::new(),
    }
}

fn agent(model: ScriptModel, calls: Arc<AtomicUsize>) -> Result<ChildAgent, AdapterError> {
    Ok(ChildAgent {
        model: Box::new(model),
        tools: Box::new(EchoTools { calls }),
        session: Box::new(MemorySession::new()),
        model_name: Some("child-model".to_owned()),
        provider: Some("custom".to_owned()),
    })
}

fn single_host(limits: DelegationLimits, depth: u32, model: ScriptModel) -> Arc<StubHost> {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    Arc::new(StubHost::new(
        limits,
        depth,
        Arc::new(move |_request| agent_clone(&model, &calls_clone)),
    ))
}

fn agent_clone(model: &ScriptModel, calls: &Arc<AtomicUsize>) -> Result<ChildAgent, AdapterError> {
    Ok(ChildAgent {
        model: Box::new(ScriptModel {
            steps: model
                .steps
                .iter()
                .map(|action| match action {
                    Action::Reply(reply) => Action::Reply(reply.clone()),
                    Action::Delay(duration, reply) => Action::Delay(*duration, reply.clone()),
                    Action::Barrier(barrier, reply) => {
                        Action::Barrier(Arc::clone(barrier), reply.clone())
                    }
                })
                .collect(),
            repeat: model.repeat.clone(),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        tools: Box::new(EchoTools {
            calls: Arc::clone(calls),
        }),
        session: Box::new(MemorySession::new()),
        model_name: Some("child-model".to_owned()),
        provider: Some("custom".to_owned()),
    })
}

#[tokio::test]
async fn joined_results_are_sorted_and_delegation_context_is_bounded() {
    let limits = DelegationLimits {
        max_spawn_depth: 2,
        ..DelegationLimits::default()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let host = Arc::new(StubHost::new(
        limits.clone(),
        0,
        Arc::new(move |request| {
            let suffix = if request.task_index == 0 {
                "first"
            } else {
                "second"
            };
            agent(
                ScriptModel::new(vec![Action::Reply(text(suffix))]),
                Arc::clone(&calls_clone),
            )
        }),
    ));
    let mut first = task("Inspect module alpha thoroughly");
    first.context = Some("alpha background".to_owned());
    first.output_schema = Some(json!({"type": "object", "required": ["ok"]}));
    first.images = vec!["shot.png".to_owned()];
    let mut second = task("Inspect module beta thoroughly");
    second.context = Some("beta background".to_owned());
    let result = run_delegation(host.clone(), vec![first, second], CancellationToken::new())
        .await
        .unwrap();
    let results = result["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["task_index"], json!(0));
    assert_eq!(results[1]["task_index"], json!(1));
    assert_eq!(results[0]["status"], json!("completed"));
    assert_eq!(results[1]["summary"], json!("second"));
    // The first task's schema-contract retry sees an invalid "first" response and then
    // gets no second scripted reply, so its raw text remains as an invalid-schema deliverable.
    assert_eq!(results[0]["schema_valid"], json!(false));
    assert!(results[0]["schema_retries"].is_number());
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].task_index, 0);
    assert_eq!(requests[0].goal, "Inspect module alpha thoroughly");
    assert_eq!(requests[0].depth, 1);
    assert_eq!(requests[0].role, SubagentRole::Orchestrator);
    assert_eq!(requests[0].max_iterations, limits.max_iterations);
    assert_eq!(
        requests[0].parent_session_id.as_deref(),
        Some("parent-session")
    );
    assert_eq!(requests[0].images, vec!["shot.png"]);
    assert!(
        requests[0]
            .context
            .as_deref()
            .unwrap()
            .contains("alpha background")
    );
    assert!(
        requests[0]
            .context
            .as_deref()
            .unwrap()
            .contains("OUTPUT CONTRACT")
    );
    assert!(
        requests[0]
            .system_prompt
            .contains("CAN spawn your own subagents")
    );
    assert!(requests[0].system_prompt.contains("/workspace"));
    assert_eq!(requests[1].role, SubagentRole::Orchestrator);
}

#[tokio::test]
async fn depth_and_concurrency_limits_fail_before_spawning() {
    let depth_host = single_host(DelegationLimits::default(), 1, ScriptModel::new(Vec::new()));
    let error = run_delegation(depth_host, vec![task("one task")], CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.contains("Delegation depth limit reached"), "{error}");
    assert!(error.contains("max_spawn_depth=1"), "{error}");

    let limits = DelegationLimits {
        max_concurrent_children: 2,
        ..DelegationLimits::default()
    };
    let concurrency_host = single_host(limits, 0, ScriptModel::new(Vec::new()));
    let error = run_delegation(
        concurrency_host,
        vec![task("one task"), task("two task"), task("three")],
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(error.contains("Too many tasks: 3"), "{error}");
    assert!(error.contains("max_concurrent_children is 2"), "{error}");
}

#[tokio::test]
async fn parallel_children_run_concurrently() {
    let barrier = Arc::new(Barrier::new(2));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let host = Arc::new(StubHost::new(
        DelegationLimits::default(),
        0,
        Arc::new(move |request| {
            let reply = text(&format!("done-{}", request.task_index));
            agent(
                ScriptModel::new(vec![Action::Barrier(Arc::clone(&barrier), reply)]),
                Arc::clone(&calls_clone),
            )
        }),
    ));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_delegation(
            host,
            vec![
                task("Inspect alpha carefully"),
                task("Inspect beta carefully"),
            ],
            CancellationToken::new(),
        ),
    )
    .await
    .expect("both children must reach the barrier concurrently")
    .unwrap();
    let results = result["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["summary"], json!("done-0"));
    assert_eq!(results[1]["summary"], json!("done-1"));
}

#[tokio::test]
async fn max_iterations_bounds_a_child_tool_loop() {
    let tool_call = |id: &str| {
        Action::Reply(ModelReply::ToolCalls {
            calls: vec![ToolCall {
                id: id.to_owned(),
                name: "echo".to_owned(),
                arguments: json!({"text": "hello"}),
            }],
            content: None,
            reasoning: Vec::new(),
        })
    };
    let host = single_host(
        DelegationLimits {
            max_iterations: 2,
            ..DelegationLimits::default()
        },
        0,
        ScriptModel::new(vec![tool_call("call-1"), tool_call("call-2")]),
    );
    let result = run_delegation(host, vec![task("loop forever")], CancellationToken::new())
        .await
        .unwrap();
    let entry = &result["results"][0];
    assert_eq!(entry["exit_reason"], json!("max_iterations"));
    assert_eq!(entry["truncated"], json!(true));
    assert_eq!(entry["status"], json!("failed"));
    assert_eq!(entry["api_calls"], json!(2));
    assert_eq!(entry["tool_trace"].as_array().unwrap().len(), 2);
    assert_eq!(entry["tool_trace"][0]["tool"], json!("echo"));
    assert_eq!(entry["tool_trace"][0]["status"], json!("ok"));
}

#[tokio::test]
async fn cancellation_and_timeout_produce_interrupted_and_timeout_entries() {
    let host = single_host(
        DelegationLimits::default(),
        0,
        ScriptModel::new(vec![Action::Delay(Duration::from_secs(5), text("late"))]),
    );
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_delegation(host, vec![task("cancel me")], cancel),
    )
    .await
    .expect("cancellation must settle the child promptly")
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(result["results"][0]["status"], json!("interrupted"));
    assert_eq!(result["results"][0]["exit_reason"], json!("interrupted"));

    let host = single_host(
        DelegationLimits {
            child_timeout: Some(Duration::from_millis(40)),
            ..DelegationLimits::default()
        },
        0,
        ScriptModel::new(vec![Action::Delay(Duration::from_secs(5), text("late"))]),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_delegation(host, vec![task("timeout me")], CancellationToken::new()),
    )
    .await
    .expect("child timeout must settle promptly")
    .unwrap();
    assert_eq!(result["results"][0]["status"], json!("timeout"));
    assert!(
        result["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
}

#[tokio::test]
async fn output_schema_retries_once_and_validates() {
    let valid = r#"{"city": "Oslo"}"#;
    let host = single_host(
        DelegationLimits::default(),
        0,
        ScriptModel::new(vec![
            Action::Reply(text("I could not produce JSON")),
            Action::Reply(text(valid)),
        ]),
    );
    let mut first = task("Produce the address");
    first.output_schema = Some(json!({
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"]
    }));
    let result = run_delegation(host, vec![first], CancellationToken::new())
        .await
        .unwrap();
    let entry = &result["results"][0];
    assert_eq!(entry["status"], json!("completed"));
    assert_eq!(entry["schema_valid"], json!(true));
    assert_eq!(entry["schema_retries"], json!(1));
    assert_eq!(entry["summary"], json!(valid));
    assert!(entry.get("schema_errors").is_none());
}

#[tokio::test]
async fn invalid_schema_keeps_raw_summary_and_reports_errors() {
    let host = single_host(
        DelegationLimits::default(),
        0,
        ScriptModel::new(vec![
            Action::Reply(text("{\"zip\": \"10115\"}")),
            Action::Reply(text("still not json")),
        ]),
    );
    let mut task = task("Produce the address");
    task.output_schema = Some(json!({
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"]
    }));
    let result = run_delegation(host, vec![task], CancellationToken::new())
        .await
        .unwrap();
    let entry = &result["results"][0];
    assert_eq!(entry["status"], json!("completed"));
    assert_eq!(entry["schema_valid"], json!(false));
    assert_eq!(entry["schema_retries"], json!(1));
    assert_eq!(entry["summary"], json!("still not json"));
    assert!(!entry["schema_errors"].as_array().unwrap().is_empty());
    assert!(
        entry["schema_note"]
            .as_str()
            .unwrap()
            .contains("UNVALIDATED")
    );
}

#[tokio::test]
async fn over_budget_summary_is_trimmed_and_spilled() {
    let long = "line one\n".repeat(400);
    let calls = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(StubHost {
        limits: DelegationLimits {
            max_summary_chars: 100,
            ..DelegationLimits::default()
        },
        depth: 0,
        workspace: Some("/workspace".to_owned()),
        spawn_fn: {
            let long = long.clone();
            Arc::new(move |_request| {
                agent(
                    ScriptModel::new(vec![Action::Reply(text(&long))]),
                    Arc::clone(&calls),
                )
            })
        },
        requests: Arc::new(Mutex::new(Vec::new())),
        spill: Some("/tmp/spilled.txt".to_owned()),
        hook_events: Arc::new(Mutex::new(Vec::new())),
    });
    let result = run_delegation(
        host,
        vec![task("Summarize everything")],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let entry = &result["results"][0];
    assert_eq!(entry["summary_truncated"], json!(true));
    assert_eq!(entry["summary_full_path"], json!("/tmp/spilled.txt"));
    let summary = entry["summary"].as_str().unwrap();
    assert!(summary.contains("SUMMARY TRUNCATED"));
    assert!(summary.contains("/tmp/spilled.txt"));
    assert!(summary.len() < long.len());
}

#[tokio::test]
async fn spawn_errors_become_error_entries() {
    let host = Arc::new(StubHost::new(
        DelegationLimits::default(),
        0,
        Arc::new(|_request| Err(std::io::Error::other("no provider route").into())),
    ));
    let result = run_delegation(host, vec![task("route failure")], CancellationToken::new())
        .await
        .unwrap();
    let entry = &result["results"][0];
    assert_eq!(entry["status"], json!("error"));
    assert_eq!(entry["error"], json!("no provider route"));
    assert_eq!(entry["task_index"], json!(0));
}

#[tokio::test]
async fn leaf_prompt_has_no_delegation_capability() {
    let host = single_host(
        DelegationLimits {
            max_spawn_depth: 1,
            ..DelegationLimits::default()
        },
        0,
        ScriptModel::new(vec![Action::Reply(text("ok"))]),
    );
    let result = run_delegation(
        host.clone(),
        vec![task("leaf work")],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["results"][0]["status"], json!("completed"));
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests[0].role, SubagentRole::Leaf);
    assert!(
        !requests[0]
            .system_prompt
            .contains("CAN spawn your own subagents")
    );
}
#[tokio::test]
async fn subagent_lifecycle_hooks_fire_start_and_stop_with_metadata() {
    let host = single_host(
        DelegationLimits::default(),
        0,
        ScriptModel::new(vec![Action::Reply(text("done work"))]),
    );
    let events = Arc::clone(&host.hook_events);
    let host_dyn: Arc<dyn SubagentHost> = host.clone();
    let result = run_delegation(
        host_dyn,
        vec![task("inspect alpha")],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["results"][0]["status"], "completed");

    let events = events.lock().unwrap().clone();
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["subagent_start", "subagent_stop"]);
    let start = &events[0].1;
    assert_eq!(start["parent_session_id"], "parent-session");
    assert_eq!(start["parent_turn_id"], "turn-1");
    assert_eq!(start["parent_subagent_id"], "parent-sa");
    assert_eq!(start["child_session_id"], "child-session");
    assert!(
        start["child_subagent_id"]
            .as_str()
            .unwrap()
            .starts_with("sa-0-")
    );
    assert_eq!(start["child_role"], "leaf");
    assert_eq!(start["child_goal"], "inspect alpha");

    let stop = &events[1].1;
    assert_eq!(stop["parent_session_id"], "parent-session");
    assert_eq!(stop["parent_turn_id"], "turn-1");
    assert_eq!(stop["child_session_id"], "child-session");
    assert_eq!(stop["child_role"], "leaf");
    assert_eq!(stop["child_summary"], "done work");
    assert_eq!(stop["child_status"], "completed");
    assert_eq!(stop["tool_call_history"], json!([]));
    assert!(stop["duration_ms"].as_u64().is_some());
}
