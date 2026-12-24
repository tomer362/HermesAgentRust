#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::clock::FakeClock;
use hermes_runtime::subagent::{
    BackgroundDispatchOptions, BackgroundRunRequest, BackgroundSubagentRegistry,
    BackgroundSubagentRunner, ChildAgent, ChildRequest, DelegationLimits, SubagentHost,
    SubagentTask,
};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation,
};
use hermes_tools::delegate_task::DelegateTask;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

type SpawnFn = Arc<dyn Fn(&ChildRequest) -> Result<ChildAgent, AdapterError> + Send + Sync>;

struct StubHost {
    spawn_fn: SpawnFn,
}
impl StubHost {
    fn refusing() -> Self {
        Self {
            spawn_fn: Arc::new(|_| Err(std::io::Error::other("sync spawn refused").into())),
        }
    }
}

#[async_trait]
impl SubagentHost for StubHost {
    fn limits(&self) -> DelegationLimits {
        DelegationLimits::default()
    }
    fn depth(&self) -> u32 {
        0
    }
    fn parent_session_id(&self) -> Option<String> {
        Some("parent-session".to_owned())
    }
    fn parent_model(&self) -> Option<String> {
        Some("parent-model".to_owned())
    }
    fn workspace_path(&self) -> Option<String> {
        Some("/workspace".to_owned())
    }
    async fn spawn(&self, request: ChildRequest) -> Result<ChildAgent, AdapterError> {
        (self.spawn_fn)(&request)
    }
}

struct ToolRunner {
    started: watch::Sender<bool>,
    observed: Mutex<Vec<String>>,
}

#[async_trait]
impl BackgroundSubagentRunner for ToolRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request
            .activity
            .set_child_session_id(&format!("child-{}", request.subagent_id));
        if request.resume.is_some() {
            return Ok(json!({
                "task_index": 0,
                "status": "completed",
                "summary": format!("continued: {}", request.goal),
                "exit_reason": "completed",
                "model": "fake-model",
            }));
        }
        self.started.send_replace(true);
        let text = request.steer.wait_drained().await;
        self.observed.lock().unwrap().push(text.clone());
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": format!("steered: {text}"),
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn delegate_task_background_actions_use_injected_registry_and_keep_sync_default() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(ToolRunner {
        started: watch::channel(false).0,
        observed: Mutex::new(Vec::new()),
    });
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(100.0)),
        dir.path().to_path_buf(),
    ));
    let tool = DelegateTask::new();
    tool.set_host(Arc::new(StubHost::refusing()));
    tool.set_registry(Arc::clone(&registry));
    let mut started = runner.started.subscribe();
    let spawned: Value = serde_json::from_str(
        &tool
            .invoke(
                &json!({"goal": "inspect background tool", "background": true}),
                CancellationToken::new(),
            )
            .await,
    )
    .unwrap();
    assert_eq!(spawned["status"], json!("dispatched"));
    let id = spawned["subagent_ids"][0].as_str().unwrap().to_owned();
    let _ = started.wait_for(|value| *value).await;
    let listed: Value = serde_json::from_str(
        &tool
            .invoke(&json!({"action": "list"}), CancellationToken::new())
            .await,
    )
    .unwrap();
    assert_eq!(listed["action"], json!("list"));
    assert_eq!(listed["count"], json!(1));
    assert_eq!(listed["subagents"][0]["subagent_id"], json!(id));
    let steered: Value = serde_json::from_str(
        &tool
            .invoke(
                &json!({"action": "steer", "subagent_id": id, "message": "be concise"}),
                CancellationToken::new(),
            )
            .await,
    )
    .unwrap();
    assert_eq!(steered["status"], json!("queued"));
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["summary"], json!("steered: be concise"));
    let continued: Value = serde_json::from_str(
        &tool
            .invoke(
                &json!({"action": "continue", "subagent_id": id, "message": "next step"}),
                CancellationToken::new(),
            )
            .await,
    )
    .unwrap();
    assert_eq!(continued["status"], json!("dispatched"));
    assert_eq!(continued["subagent_ids"], json!([id]));
    let entered = registry.wait_for_terminal(&id).await;
    assert_eq!(entered["summary"], json!("continued: next step"));
    let unknown: Value = serde_json::from_str(
        &tool
            .invoke(&json!({"action": "pause"}), CancellationToken::new())
            .await,
    )
    .unwrap();
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("Unknown action")
    );

    // Without a registry, live actions explain the synchronous-only session and `background`
    // falls back to the joined batch path instead of dropping the task.
    let sync_tool = DelegateTask::new();
    sync_tool.set_host(Arc::new(StubHost {
        spawn_fn: Arc::new(|_request| Ok(sync_child())),
    }));
    let unavailable: Value = serde_json::from_str(
        &sync_tool
            .invoke(&json!({"action": "list"}), CancellationToken::new())
            .await,
    )
    .unwrap();
    assert!(
        unavailable["error"]
            .as_str()
            .unwrap()
            .contains("background delegation is not enabled")
    );
    let joined: Value = serde_json::from_str(
        &sync_tool
            .invoke(
                &json!({"goal": "joined child", "background": true}),
                CancellationToken::new(),
            )
            .await,
    )
    .unwrap();
    assert_eq!(joined["results"][0]["summary"], json!("sync summary"));
    assert_eq!(joined["results"][0]["status"], json!("completed"));
}

struct OneReplyModel {
    replies: VecDeque<ModelReply>,
}

#[async_trait]
impl Model for OneReplyModel {
    async fn reply(
        &mut self,
        _messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        Ok(self
            .replies
            .pop_front()
            .unwrap_or_else(|| ModelReply::Text {
                chunks: vec!["sync summary".to_owned()],
                reasoning: Vec::new(),
            }))
    }
}

struct NoopTools;

#[async_trait]
impl ToolDispatcher for NoopTools {
    fn prepare(&self, _call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }
    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Approved
    }
    async fn invoke(&self, _call: &ToolCall, _history: &[Message]) -> Result<String, AdapterError> {
        Ok(String::new())
    }
}

struct SimpleSession {
    id: SessionId,
    messages: Vec<Message>,
}

#[async_trait]
impl Session for SimpleSession {
    fn id(&self) -> &SessionId {
        &self.id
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

fn sync_child() -> ChildAgent {
    ChildAgent {
        model: Box::new(OneReplyModel {
            replies: VecDeque::new(),
        }),
        tools: Box::new(NoopTools),
        session: Box::new(SimpleSession {
            id: SessionId::try_from("sync-child-session".to_owned()).unwrap(),
            messages: Vec::new(),
        }),
        model_name: Some("parent-model".to_owned()),
        provider: Some("custom".to_owned()),
    }
}

#[tokio::test]
async fn background_dispatch_rejects_invalid_tasks_before_spawning() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::new(ToolRunner {
            started: watch::channel(false).0,
            observed: Mutex::new(Vec::new()),
        }),
        Arc::new(FakeClock::new(1.0)),
        dir.path().to_path_buf(),
    ));
    let error = registry
        .dispatch(
            Some("parent".to_owned()),
            vec![SubagentTask {
                goal: "x".to_owned(),
                context: None,
                output_schema: None,
                images: Vec::new(),
                group: None,
            }],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    assert_eq!(error["status"], json!("dispatched"));
    let empty = registry
        .dispatch(
            Some("parent".to_owned()),
            Vec::new(),
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert!(empty.contains("No tasks provided"));
}
