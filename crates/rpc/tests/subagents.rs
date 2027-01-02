#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{SessionId, TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_stdio;
use hermes_runtime::clock::FakeClock;
use hermes_runtime::subagent::{
    BackgroundDispatchOptions, BackgroundRunRequest, BackgroundSubagentRegistry,
    BackgroundSubagentRunner, SubagentTask,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
    pending: VecDeque<Value>,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(async move {
            let _ = serve_stdio(server, server_read, server_write).await;
        });
        let (client_read, client_write) = tokio::io::split(client_io);
        let mut wire = Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
            pending: VecDeque::new(),
        };
        let ready = wire.read_frame().await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        wire
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(&frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let frame = self.read_transport_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            // Preserve event frames that raced ahead of the response so later waits see them.
            self.pending.push_back(frame);
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
    }

    async fn read_frame(&mut self) -> Value {
        if let Some(frame) = self.pending.pop_front() {
            return frame;
        }
        self.read_transport_frame().await
    }

    async fn read_transport_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a frame arrived");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return serde_json::from_str(line).expect("valid frame json");
        }
    }

    async fn wait_completion(&mut self) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"] == "message.complete"
            {
                return frame["params"]["payload"].clone();
            }
        }
    }
}

struct NoopRunner;

#[async_trait]
impl TurnRunner for NoopRunner {
    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            response: String::new(),
            usage: TokenUsage::default(),
            model: "fake".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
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

struct SteerRunner {
    started: watch::Sender<bool>,
    observed: Mutex<Vec<String>>,
}

#[async_trait]
impl BackgroundSubagentRunner for SteerRunner {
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

struct CancelRunner {
    started: watch::Sender<bool>,
}

#[async_trait]
impl BackgroundSubagentRunner for CancelRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request.activity.set_child_session_id("child-cancel");
        self.started.send_replace(true);
        request.cancel.cancelled().await;
        Ok(json!({
            "task_index": request.task_index,
            "status": "interrupted",
            "summary": "Operation interrupted.",
            "error": "Operation interrupted.",
            "exit_reason": "interrupted",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn subagent_list_roster_tail_steer_and_continue_over_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(SteerRunner {
        started: watch::channel(false).0,
        observed: Mutex::new(Vec::new()),
    });
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(100.0)),
        dir.path().to_path_buf(),
    ));
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(NoopRunner))
        .with_subagent_registry(Arc::clone(&registry));
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Parent"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let other = wire
        .result("session.create", json!({"title": "Other"}))
        .await;
    let other_id = other["session_id"].as_str().unwrap().to_owned();
    let mut started = runner.started.subscribe();

    let handle = registry
        .dispatch(
            Some(sid.clone()),
            vec![task("inspect rpc child")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let _ = started.wait_for(|value| *value).await;

    let roster = wire.result("subagent.roster", json!({})).await;
    assert_eq!(roster["sessions"][0]["session_id"], json!(sid));
    assert_eq!(roster["sessions"][0]["subagents"], json!(1));

    let listed = wire
        .result("subagent.list", json!({"session_id": sid}))
        .await;
    assert_eq!(listed["subagents"][0]["subagent_id"], json!(id));
    assert_eq!(listed["subagents"][0]["goal"], json!("inspect rpc child"));
    assert_eq!(listed["subagents"][0]["accepting_steer"], json!(true));
    assert_eq!(listed["delegations"], json!([]));

    let tail = wire
        .result(
            "subagent.tail",
            json!({"session_id": sid, "subagent_id": id}),
        )
        .await;
    assert_eq!(tail["available"], json!(true));
    assert!(
        tail["text"]
            .as_str()
            .unwrap()
            .contains("kickoff: inspect rpc child")
    );
    let foreign_tail = wire
        .result(
            "subagent.tail",
            json!({"session_id": other_id, "subagent_id": id}),
        )
        .await;
    assert_eq!(foreign_tail["available"], json!(false));

    let rejected = wire
        .result(
            "subagent.steer",
            json!({"session_id": other_id, "subagent_id": id, "text": "hijack"}),
        )
        .await;
    assert_eq!(rejected["status"], json!("rejected"));
    let queued = wire
        .result(
            "subagent.steer",
            json!({"session_id": sid, "subagent_id": id, "text": "focus on tests"}),
        )
        .await;
    assert_eq!(queued["status"], json!("queued"));
    assert_eq!(queued["text"], json!("focus on tests"));
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["summary"], json!("steered: focus on tests"));

    let continued = wire
        .result(
            "subagent.continue",
            json!({"session_id": sid, "subagent_id": id, "message": "next step"}),
        )
        .await;
    assert_eq!(continued["status"], json!("dispatched"));
    assert_eq!(continued["subagent_ids"], json!([id]));
    let resumed = registry.wait_for_terminal(&id).await;
    assert_eq!(resumed["summary"], json!("continued: next step"));

    let listed_after = wire
        .result("subagent.list", json!({"session_id": sid}))
        .await;
    assert_eq!(listed_after["subagents"][0]["finished"], json!(true));

    let missing_id = wire
        .error(
            "subagent.steer",
            json!({"session_id": sid, "text": "hello"}),
        )
        .await;
    assert_eq!(missing_id["code"], json!(4000));
    assert!(
        missing_id["message"]
            .as_str()
            .unwrap()
            .contains("subagent_id required")
    );
    let missing_text = wire
        .error(
            "subagent.steer",
            json!({"session_id": sid, "subagent_id": id}),
        )
        .await;
    assert_eq!(missing_text["code"], json!(4002));
    let extra = wire
        .error(
            "subagent.tail",
            json!({"session_id": sid, "subagent_id": id, "bogus": true}),
        )
        .await;
    assert_eq!(extra["code"], json!(4000));
}

#[tokio::test]
async fn subagent_interrupt_cancels_and_completion_notice_is_deliverable() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(CancelRunner {
        started: watch::channel(false).0,
    });
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(20.0)),
        dir.path().to_path_buf(),
    ));
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(NoopRunner))
        .with_subagent_registry(Arc::clone(&registry));
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Parent"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let mut started = runner.started.subscribe();
    let handle = registry
        .dispatch(
            Some(sid.clone()),
            vec![task("cancel over rpc")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let _ = started.wait_for(|value| *value).await;
    let interrupted = wire
        .result(
            "subagent.interrupt",
            json!({"session_id": sid, "subagent_id": id}),
        )
        .await;
    assert_eq!(interrupted["found"], json!(true));
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["status"], json!("interrupted"));
    let second = wire
        .result(
            "subagent.interrupt",
            json!({"session_id": sid, "subagent_id": id}),
        )
        .await;
    assert_eq!(second["found"], json!(false));
    let notices = registry.drain_session_notices(&sid);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].1.contains("[ASYNC DELEGATION COMPLETE"));
    assert!(notices[0].1.contains("interrupted"));
}

#[tokio::test]
async fn rpc_profile_backend_keeps_joined_delegation_default() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: parent-model\nplatform_toolsets:\n  tui:\n    - delegation\n",
    )
    .unwrap();
    let fixture = root.join("fixture.json");
    std::fs::write(
        &fixture,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [{
                    "id": "d1", "name": "delegate_task",
                    "arguments": {"goal": "inspect rpc joined child"}
                }]}},
                {"reply": {"type": "text", "chunks": ["parent done"]}}
            ],
            "delegation": {"steps": [
                {"reply": {"type": "text", "chunks": ["rpc child"]}}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Joined"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "delegate"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let completion = wire.wait_completion().await;
    assert_eq!(completion["status"], json!("complete"));
    assert_eq!(completion["text"], json!("parent done"));
    let parsed: SessionId = sid.parse().unwrap();
    let rows = hermes_sqlite::session_export_messages(root.clone(), parsed)
        .await
        .unwrap();
    let payloads: Vec<String> = rows.into_iter().map(|row| row.payload).collect();
    let joined = payloads
        .iter()
        .find(|payload| payload.contains("rpc child"))
        .unwrap_or_else(|| panic!("joined child result missing from {payloads:?}"));
    assert!(joined.contains("results") && joined.contains("completed"));
}

struct NoticeRunner {
    pending: Mutex<VecDeque<(Value, String)>>,
    texts: Mutex<Vec<String>>,
    runs: Mutex<usize>,
}

impl NoticeRunner {
    fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            texts: Mutex::new(Vec::new()),
            runs: Mutex::new(0),
        }
    }

    fn push_notice(&self, sid: &str) {
        self.pending.lock().unwrap().push_back((
            json!({"type": "completion", "session_id": sid}),
            format!("[IMPORTANT: Background process {sid} completed normally (exit code 0).]"),
        ));
    }
}

#[async_trait]
impl TurnRunner for NoticeRunner {
    fn drain_turn_notifications(&self, _session_id: &str) -> Vec<(Value, String)> {
        self.pending.lock().unwrap().drain(..).collect()
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.texts.lock().unwrap().push(request.text);
        let run = {
            let mut runs = self.runs.lock().unwrap();
            let current = *runs;
            *runs += 1;
            current
        };
        if run == 0 {
            self.push_notice("proc_after_turn");
        }
        Ok(TurnOutcome {
            response: format!("reply-{run}"),
            usage: TokenUsage::default(),
            model: "fake".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

struct DoneRunner;

#[async_trait]
impl BackgroundSubagentRunner for DoneRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request.activity.set_child_session_id("child-reentry");
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": "background child done",
            "api_calls": 1,
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

struct ReentryRunner {
    registry: Arc<BackgroundSubagentRegistry>,
    texts: Mutex<Vec<String>>,
    runs: Mutex<usize>,
}

#[async_trait]
impl TurnRunner for ReentryRunner {
    async fn run(
        &self,
        request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.texts.lock().unwrap().push(request.text.clone());
        let run = {
            let mut runs = self.runs.lock().unwrap();
            let current = *runs;
            *runs += 1;
            current
        };
        if run == 0 {
            let handle = self
                .registry
                .dispatch(
                    Some(request.session_id.to_string()),
                    vec![task("reenter background child")],
                    BackgroundDispatchOptions::default(),
                )
                .unwrap();
            let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
            let _ = self.registry.wait_for_terminal(&id).await;
        }
        Ok(TurnOutcome {
            response: format!("reply-{run}"),
            usage: TokenUsage::default(),
            model: "fake".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

#[tokio::test]
async fn rpc_background_subagent_completion_reenters_as_followup_turn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::new(DoneRunner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(10.0)),
        dir.path().to_path_buf(),
    ));
    let runner = Arc::new(ReentryRunner {
        registry: Arc::clone(&registry),
        texts: Mutex::new(Vec::new()),
        runs: Mutex::new(0),
    });
    let server = RpcServer::new(
        dir.path().to_path_buf(),
        Arc::clone(&runner) as Arc<dyn TurnRunner>,
    )
    .with_subagent_registry(Arc::clone(&registry));
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Reentry"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "dispatch background child"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let first = wire.wait_completion().await;
    assert_eq!(first["text"], json!("reply-0"));
    let second = wire.wait_completion().await;
    assert_eq!(second["text"], json!("reply-1"));
    let texts = runner.texts.lock().unwrap();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[1].contains("[ASYNC DELEGATION COMPLETE")
            && texts[1].contains("background child done"),
        "{}",
        texts[1]
    );
}

#[tokio::test]
async fn rpc_drains_completion_notices_at_admission_and_after_turns() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(NoticeRunner::new());
    let server = RpcServer::new_without_idle_poller(
        dir.path().to_path_buf(),
        Arc::clone(&runner) as Arc<dyn TurnRunner>,
    );
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Notices"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "first prompt"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let first = wire.wait_completion().await;
    assert_eq!(first["status"], json!("complete"));
    assert_eq!(first["text"], json!("reply-0"));
    // The completion notice queued during the turn starts its own follow-up turn.
    let second = wire.wait_completion().await;
    assert_eq!(second["status"], json!("complete"));
    assert_eq!(second["text"], json!("reply-1"));
    // Let the post-turn loop observe no pending turns and go idle before injecting a notice
    // that should be drained at the next admission.
    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let texts = runner.texts.lock().unwrap();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert_eq!(texts[0], "first prompt");
        assert!(
            texts[1].contains("[IMPORTANT: Background process proc_after_turn"),
            "{}",
            texts[1]
        );
    }

    // A notice pending at user-turn admission is drained into that prompt instead of being lost.
    runner.push_notice("proc_before_admit");
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "second prompt"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let third = wire.wait_completion().await;
    assert_eq!(third["text"], json!("reply-2"));
    {
        let texts = runner.texts.lock().unwrap();
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert!(
            texts[2].contains("[IMPORTANT: Background process proc_before_admit"),
            "{}",
            texts[2]
        );
        assert!(texts[2].contains("second prompt"));
    }
}
