#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::clock::FakeClock;
use hermes_runtime::subagent::{
    AUTO_RESUME_MESSAGE, AutoResumePolicy, BackgroundChildActivity, BackgroundDispatchOptions,
    BackgroundRunRequest, BackgroundSubagentRegistry, BackgroundSubagentRunner, ChildAgent,
    ChildRequest, CompletionDelivery, DelegationLimits, DeliveryOutcome, HostBackgroundRunner,
    RecordingDelivery, StallConfig, SubagentCompletionRecord, SubagentHost, SubagentJournal,
    SubagentStatusRecord, SubagentTask,
};

// Durable journal test helpers above implement `load`/`list` on `MemoryJournal`.
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation,
};
use serde_json::{Value, json};
use tokio::sync::watch;

fn task(goal: &str) -> SubagentTask {
    SubagentTask {
        goal: goal.to_owned(),
        context: None,
        output_schema: None,
        images: Vec::new(),
        group: None,
    }
}

async fn wait_flag(mut receiver: watch::Receiver<bool>) {
    let _ = receiver.wait_for(|value| *value).await;
}

#[derive(Default)]
struct MemoryJournal {
    records: Mutex<Vec<SubagentStatusRecord>>,
    completions: Mutex<Vec<SubagentCompletionRecord>>,
}

impl SubagentJournal for MemoryJournal {
    fn record(&self, record: &SubagentStatusRecord) {
        self.records.lock().unwrap().push(record.clone());
    }

    fn load(&self, subagent_id: &str) -> Option<SubagentStatusRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|record| record.subagent_id == subagent_id)
            .cloned()
    }

    fn list(&self) -> Vec<SubagentStatusRecord> {
        let mut latest: std::collections::BTreeMap<String, SubagentStatusRecord> =
            std::collections::BTreeMap::new();
        for record in self.records.lock().unwrap().iter() {
            latest.insert(record.subagent_id.clone(), record.clone());
        }
        latest.into_values().collect()
    }

    fn record_completion(&self, record: &SubagentCompletionRecord) {
        let mut completions = self.completions.lock().unwrap();
        if let Some(existing) = completions
            .iter_mut()
            .find(|existing| existing.delegation_id == record.delegation_id)
        {
            *existing = record.clone();
        } else {
            completions.push(record.clone());
        }
    }

    fn load_completion(&self, delegation_id: &str) -> Option<SubagentCompletionRecord> {
        self.completions
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.delegation_id == delegation_id)
            .cloned()
    }

    fn list_completions(&self) -> Vec<SubagentCompletionRecord> {
        self.completions.lock().unwrap().clone()
    }
}

impl MemoryJournal {
    fn records(&self) -> Vec<SubagentStatusRecord> {
        self.records.lock().unwrap().clone()
    }

    fn completions(&self) -> Vec<SubagentCompletionRecord> {
        self.completions.lock().unwrap().clone()
    }
}

struct ImmediateRunner {
    limits: DelegationLimits,
    requests: Mutex<Vec<(String, Option<String>, String)>>,
    summary: String,
}

impl ImmediateRunner {
    fn new(summary: &str) -> Self {
        Self {
            limits: DelegationLimits::default(),
            requests: Mutex::new(Vec::new()),
            summary: summary.to_owned(),
        }
    }
}

#[async_trait]
impl BackgroundSubagentRunner for ImmediateRunner {
    fn limits(&self) -> DelegationLimits {
        self.limits.clone()
    }

    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request.activity.set_child_session_id("child-session-1");
        self.requests.lock().unwrap().push((
            request.subagent_id.clone(),
            request
                .resume
                .as_ref()
                .map(|resume| resume.child_session_id.clone()),
            request.goal.clone(),
        ));
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": self.summary,
            "api_calls": 1,
            "duration_seconds": 0.25,
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn default_notice_delivery_redacts_and_renders_async_event() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::default());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::new(ImmediateRunner::new(
                "Bearer abcdefghijklmnop sk-proj-secretvalue1234567890",
            )),
            Arc::new(FakeClock::new(100.0)),
            dir.path().to_path_buf(),
        )
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let handle = registry
        .dispatch(
            Some("parent-1".to_owned()),
            vec![task("inspect the module")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    assert_eq!(handle["status"], json!("dispatched"));
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["status"], json!("completed"));
    assert!(
        !entry["summary"]
            .as_str()
            .unwrap()
            .contains("secretvalue1234567890")
    );
    assert!(
        !entry["summary"]
            .as_str()
            .unwrap()
            .contains("abcdefghijklmnop")
    );

    let drained = registry.drain_notifications("parent-1", None, false);
    assert_eq!(drained.len(), 1);
    let (event, text) = &drained[0];
    assert_eq!(event["type"], json!("async_delegation"));
    assert_eq!(event["subagent_id"], json!(id));
    assert!(text.contains("[ASYNC DELEGATION COMPLETE"));
    assert!(text.contains("inspect the module"));
    assert!(!text.contains("secretvalue1234567890"));

    let records = journal.records();
    assert_eq!(records.first().unwrap().status, "running");
    let completed = records.last().unwrap();
    assert_eq!(completed.status, "completed");
    assert_eq!(
        completed.child_session_id.as_deref(),
        Some("child-session-1")
    );
    assert!(
        completed
            .transcript_tail
            .as_deref()
            .unwrap_or("")
            .contains("kickoff")
    );
    assert!(
        !completed
            .summary
            .as_deref()
            .unwrap_or("")
            .contains("secretvalue1234567890")
    );
    let transcript = handle["live_transcripts"][0].as_str().unwrap();
    assert!(std::path::Path::new(transcript).is_file());
}

struct SteerRunner {
    started: watch::Sender<bool>,
    observed: Mutex<Vec<String>>,
    resumes: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl BackgroundSubagentRunner for SteerRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request
            .activity
            .set_child_session_id(&format!("child-{}", request.subagent_id));
        self.resumes.lock().unwrap().push(
            request
                .resume
                .as_ref()
                .map(|resume| resume.child_session_id.clone()),
        );
        if request.resume.is_some() {
            return Ok(json!({
                "task_index": 0,
                "status": "completed",
                "summary": format!("continued: {}", request.goal),
                "api_calls": 1,
                "duration_seconds": 0.1,
                "exit_reason": "completed",
                "model": "fake-model",
            }));
        }
        self.started.send_replace(true);
        let steer = request.steer.wait_drained().await;
        self.observed.lock().unwrap().push(steer.clone());
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": format!("steered: {steer}"),
            "api_calls": 1,
            "duration_seconds": 0.1,
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn list_tail_steer_and_continue_are_owner_scoped_with_fake_clock() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_000.0));
    let runner = Arc::new(SteerRunner {
        started: watch::channel(false).0,
        observed: Mutex::new(Vec::new()),
        resumes: Mutex::new(Vec::new()),
    });
    let delivery = Arc::new(RecordingDelivery::new());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::clone(&clock) as Arc<dyn hermes_runtime::clock::Clock>,
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>),
    );
    let started = runner.started.subscribe();
    let handle = registry
        .dispatch(
            Some("parent-1".to_owned()),
            vec![task("inspect the parser")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let delegation_id = handle["delegation_id"].as_str().unwrap().to_owned();
    wait_flag(started).await;

    clock.advance(2.5);
    let mine = registry.list(Some("parent-1"));
    assert_eq!(mine["count"], json!(1));
    assert_eq!(mine["subagents"][0]["subagent_id"], json!(id));
    assert_eq!(mine["subagents"][0]["running_seconds"], json!(2.5));
    assert_eq!(mine["subagents"][0]["accepting_steer"], json!(true));
    assert_eq!(registry.list(Some("foreign"))["count"], json!(0));

    let transcript = handle["live_transcripts"][0].as_str().unwrap();
    let tail = registry.tail(Some("parent-1"), &id, 16_384);
    assert_eq!(tail["available"], json!(true));
    assert!(
        tail["text"]
            .as_str()
            .unwrap()
            .contains("kickoff: inspect the parser")
    );
    assert_eq!(
        registry.tail(Some("foreign"), &id, 16_384)["available"],
        json!(false)
    );
    assert!(
        tail["text"]
            .as_str()
            .unwrap()
            .contains("inspect the parser")
    );
    assert!(std::path::Path::new(transcript).is_file());

    let wrong = registry.steer(Some("foreign"), &id, "hijack").unwrap_err();
    assert!(wrong.contains("No live subagent"), "{wrong}");
    let queued = registry
        .steer(Some("parent-1"), &id, "focus on tests")
        .unwrap();
    assert_eq!(queued["status"], json!("queued"));
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["summary"], json!("steered: focus on tests"));
    assert_eq!(
        runner.observed.lock().unwrap().as_slice(),
        ["focus on tests"]
    );
    assert_eq!(registry.list(Some("parent-1"))["count"], json!(0));

    assert!(
        registry
            .steer(Some("parent-1"), &id, "late")
            .unwrap_err()
            .contains("no longer accepting")
    );

    assert!(
        registry
            .continue_subagent(
                Some("foreign"),
                &id,
                "follow up",
                BackgroundDispatchOptions::default(),
            )
            .unwrap_err()
            .contains("No finished subagent")
    );
    let continued = registry
        .continue_subagent(
            Some("parent-1"),
            &id,
            "follow up",
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    assert_eq!(continued["status"], json!("dispatched"));
    assert_ne!(continued["delegation_id"], json!(delegation_id));
    assert_eq!(continued["subagent_ids"], json!([id]));
    let resumed = registry.wait_for_terminal(&id).await;
    assert_eq!(resumed["summary"], json!("continued: follow up"));
    assert_eq!(
        runner.resumes.lock().unwrap().as_slice(),
        [None, Some(format!("child-{id}"))]
    );
    let events = delivery.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["delegation_id"], json!(delegation_id));
    assert_eq!(events[1]["delegation_id"], continued["delegation_id"]);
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
            "api_calls": 0,
            "duration_seconds": 0.5,
            "exit_reason": "interrupted",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn continue_after_restart_uses_durable_journal_resume_record() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::default());
    let first_runner = Arc::new(ImmediateRunner::new("first run"));
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&first_runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::new(FakeClock::new(10.0)),
            dir.path().to_path_buf(),
        )
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let handle = registry
        .dispatch(
            Some("parent-restart".to_owned()),
            vec![task("durable child")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let first = registry.wait_for_terminal(&id).await;
    assert_eq!(first["summary"], json!("first run"));
    assert_eq!(journal.list().len(), 1);
    let persisted = journal.load(&id).expect("durable record");
    assert_eq!(persisted.depth, 1);
    assert!(persisted.resume.is_some());

    // A fresh process has an empty in-memory recent table but the same durable journal.
    let second_runner = Arc::new(ImmediateRunner::new("continued after restart"));
    let restarted = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&second_runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::new(FakeClock::new(20.0)),
            dir.path().to_path_buf(),
        )
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let wrong_parent = restarted
        .continue_subagent(
            Some("foreign"),
            &id,
            "continue wrong owner",
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert!(
        wrong_parent.contains("No finished subagent"),
        "{wrong_parent}"
    );
    let continued = restarted
        .continue_subagent(
            Some("parent-restart"),
            &id,
            "continue from durable record",
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    assert_eq!(continued["status"], json!("dispatched"));
    assert_eq!(continued["subagent_ids"], json!([id]));
    let entry = restarted.wait_for_terminal(&id).await;
    assert_eq!(entry["summary"], json!("continued after restart"));
    let requests = second_runner.requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        vec![(
            id.clone(),
            Some("child-session-1".to_owned()),
            "continue from durable record".to_owned()
        )]
    );
}

#[tokio::test]
async fn spawn_pause_blocks_new_spawns_and_continues_but_keeps_list() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(ImmediateRunner::new("done"));
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(10.0)),
        dir.path().to_path_buf(),
    ));
    assert!(!registry.is_spawn_paused());
    assert!(registry.set_spawn_paused(true));
    let error = registry
        .dispatch(
            Some("parent-pause".to_owned()),
            vec![task("blocked spawn")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert_eq!(error, hermes_runtime::subagent::SPAWN_PAUSED_ERROR);
    assert_eq!(registry.list(Some("parent-pause"))["count"], json!(0));
    let continue_error = registry
        .continue_subagent(
            Some("parent-pause"),
            "missing",
            "continue",
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert_eq!(continue_error, hermes_runtime::subagent::SPAWN_PAUSED_ERROR);
    assert!(!registry.set_spawn_paused(false));
    let handle = registry
        .dispatch(
            Some("parent-pause".to_owned()),
            vec![task("allowed spawn")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let _ = registry.wait_for_terminal(&id).await;
}

#[tokio::test]
async fn stop_cancels_owned_child_and_records_interrupted_completion() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::default());
    let delivery = Arc::new(RecordingDelivery::new());
    let runner = Arc::new(CancelRunner {
        started: watch::channel(false).0,
    });
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::new(FakeClock::new(50.0)),
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>)
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let started = runner.started.subscribe();
    let handle = registry
        .dispatch(
            Some("parent-stop".to_owned()),
            vec![task("long task")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    wait_flag(started).await;
    assert!(
        registry
            .stop(Some("foreign"), &id)
            .unwrap_err()
            .contains("No live subagent")
    );
    let stopped = registry.stop(Some("parent-stop"), &id).unwrap();
    assert_eq!(stopped["status"], json!("interrupt_requested"));
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["status"], json!("interrupted"));
    assert_eq!(entry["exit_reason"], json!("interrupted"));
    let event = delivery.last().unwrap();
    assert_eq!(event["status"], json!("interrupted"));
    let records = journal.records();
    assert_eq!(records.first().unwrap().status, "running");
    assert_eq!(records.last().unwrap().status, "interrupted");
    assert_eq!(registry.active_count(), 0);
}

struct GateResumeRunner {
    runs: watch::Sender<u64>,
    release: watch::Receiver<bool>,
    resumes: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl BackgroundSubagentRunner for GateResumeRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        let mut runs = self.runs.subscribe();
        let count = *runs.borrow_and_update() + 1;
        self.runs.send_replace(count);
        request.activity.set_child_session_id("child-gate");
        if let Some(resume) = &request.resume {
            self.resumes
                .lock()
                .unwrap()
                .push((resume.child_session_id.clone(), request.goal.clone()));
            let mut release = self.release.clone();
            let _ = release.wait_for(|value| *value).await;
            return Ok(json!({
                "task_index": 0,
                "status": "completed",
                "summary": format!("resumed: {}", request.goal),
                "exit_reason": "completed",
                "model": "fake-model",
            }));
        }
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": "first run",
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn continue_claims_finished_child_once_and_refuses_while_running() {
    let dir = tempfile::tempdir().unwrap();
    let (runs_tx, _) = watch::channel(0_u64);
    let (release_tx, release_rx) = watch::channel(false);
    let runner = Arc::new(GateResumeRunner {
        runs: runs_tx,
        release: release_rx,
        resumes: Mutex::new(Vec::new()),
    });
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(10.0)),
        dir.path().to_path_buf(),
    ));
    let mut runs = runner.runs.subscribe();
    let handle = registry
        .dispatch(
            Some("parent".to_owned()),
            vec![task("write parser")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let first = registry.wait_for_terminal(&id).await;
    assert_eq!(first["summary"], json!("first run"));
    assert!(runs.wait_for(|count| *count >= 1).await.is_ok());

    let continued = registry
        .continue_subagent(
            Some("parent"),
            &id,
            "add tests",
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    assert_eq!(continued["subagent_ids"], json!([id]));
    assert!(runs.wait_for(|count| *count >= 2).await.is_ok());
    let again = registry
        .continue_subagent(
            Some("parent"),
            &id,
            "second follow-up",
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert!(
        again.contains("still running") && again.contains("steer"),
        "{again}"
    );
    assert_eq!(registry.list(Some("parent"))["count"], json!(1));
    assert_eq!(registry.active_count(), 1);
    release_tx.send_replace(true);
    let resumed = registry.wait_for_terminal(&id).await;
    assert_eq!(resumed["summary"], json!("resumed: add tests"));
    let resume_log = runner.resumes.lock().unwrap().clone();
    assert_eq!(
        resume_log,
        vec![("child-gate".to_owned(), "add tests".to_owned())]
    );
}

struct BatchRunner {
    limits: DelegationLimits,
}

#[async_trait]
impl BackgroundSubagentRunner for BatchRunner {
    fn limits(&self) -> DelegationLimits {
        self.limits.clone()
    }

    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request
            .activity
            .set_child_session_id(&format!("child-{}", request.task_index));
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": format!("done {}", request.task_index),
            "api_calls": 1,
            "duration_seconds": 0.2,
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn joined_and_independent_group_events_follow_completion_contract() {
    let dir = tempfile::tempdir().unwrap();
    let delivery = Arc::new(RecordingDelivery::new());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::new(BatchRunner {
                limits: DelegationLimits::default(),
            }),
            Arc::new(FakeClock::new(20.0)),
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>),
    );
    let handle = registry
        .dispatch(
            Some("parent-batch".to_owned()),
            vec![task("first task"), task("second task")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    for id in handle["subagent_ids"].as_array().unwrap() {
        registry.wait_for_terminal(id.as_str().unwrap()).await;
    }
    let events = delivery.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["is_batch"], json!(true));
    assert_eq!(events[0]["goals"], json!(["first task", "second task"]));
    assert_eq!(events[0]["results"][0]["summary"], json!("done 0"));
    assert_eq!(events[0]["results"][1]["summary"], json!("done 1"));
    assert!(
        hermes_runtime::completion_notices::format_process_notification(&events[0])
            .unwrap()
            .contains("[ASYNC DELEGATION BATCH COMPLETE")
    );

    let dir = tempfile::tempdir().unwrap();
    let delivery = Arc::new(RecordingDelivery::new());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::new(BatchRunner {
                limits: DelegationLimits {
                    independent_completions: true,
                    ..DelegationLimits::default()
                },
            }),
            Arc::new(FakeClock::new(30.0)),
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>),
    );
    let mut first = task("alpha task");
    first.group = Some("alpha".to_owned());
    let mut second = task("beta task");
    second.group = Some("beta".to_owned());
    let mut third = task("alpha second");
    third.group = Some("alpha".to_owned());
    let handle = registry
        .dispatch(
            Some("parent-groups".to_owned()),
            vec![first, second, third],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    for id in handle["subagent_ids"].as_array().unwrap() {
        registry.wait_for_terminal(id.as_str().unwrap()).await;
    }
    let events = delivery.events();
    assert_eq!(events.len(), 2);
    let mut summary: Vec<(String, Vec<i64>)> = events
        .iter()
        .map(|event| {
            (
                event["group"].as_str().unwrap_or("").to_owned(),
                event["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["task_index"].as_i64().unwrap())
                    .collect(),
            )
        })
        .collect();
    summary.sort();
    assert_eq!(
        summary,
        vec![
            ("alpha".to_owned(), vec![0, 2]),
            ("beta".to_owned(), vec![1])
        ]
    );
}

struct ScriptModel {
    calls: usize,
}

#[async_trait]
impl Model for ScriptModel {
    async fn reply(
        &mut self,
        messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.calls += 1;
        if self.calls == 1 {
            return Ok(ModelReply::ToolCalls {
                calls: vec![ToolCall {
                    id: "c1".to_owned(),
                    name: "block".to_owned(),
                    arguments: json!({}),
                }],
                content: None,
                reasoning: Vec::new(),
            });
        }
        let saw_steer = messages.iter().any(|message| match message {
            Message::User { content } => content.contains("steer now"),
            _ => false,
        });
        Ok(ModelReply::Text {
            chunks: vec![if saw_steer {
                "saw steer".to_owned()
            } else {
                "missed steer".to_owned()
            }],
            reasoning: Vec::new(),
        })
    }
}

struct BlockingTools {
    started: watch::Sender<bool>,
    release: watch::Receiver<bool>,
}

#[async_trait]
impl ToolDispatcher for BlockingTools {
    fn prepare(&self, _call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Approved
    }

    async fn invoke(&self, _call: &ToolCall, _history: &[Message]) -> Result<String, AdapterError> {
        self.started.send_replace(true);
        let mut release = self.release.clone();
        let _ = release.wait_for(|value| *value).await;
        Ok("ok".to_owned())
    }
}

struct ModelSession {
    id: SessionId,
    messages: Vec<Message>,
}

#[async_trait]
impl Session for ModelSession {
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

struct ModelHost {
    tool_started: watch::Sender<bool>,
    tool_release: watch::Receiver<bool>,
    spawned: Mutex<Vec<ChildRequest>>,
}

#[async_trait]
impl SubagentHost for ModelHost {
    fn limits(&self) -> DelegationLimits {
        DelegationLimits::default()
    }

    fn depth(&self) -> u32 {
        0
    }

    fn parent_session_id(&self) -> Option<String> {
        Some("parent-model".to_owned())
    }

    fn parent_model(&self) -> Option<String> {
        Some("fake-model".to_owned())
    }

    fn workspace_path(&self) -> Option<String> {
        Some("/workspace".to_owned())
    }

    async fn spawn(&self, request: ChildRequest) -> Result<ChildAgent, AdapterError> {
        self.spawned.lock().unwrap().push(request);
        let id = SessionId::try_from(format!(
            "child-model-{}",
            self.spawned.lock().unwrap().len()
        ))
        .map_err(|error| AdapterError::from(std::io::Error::other(error.to_string())))?;
        Ok(ChildAgent {
            model: Box::new(ScriptModel { calls: 0 }),
            tools: Box::new(BlockingTools {
                started: self.tool_started.clone(),
                release: self.tool_release.clone(),
            }),
            session: Box::new(ModelSession {
                id,
                messages: Vec::new(),
            }),
            model_name: Some("fake-model".to_owned()),
            provider: Some("custom".to_owned()),
        })
    }
}

#[tokio::test]
async fn host_background_runner_delivers_steer_into_fake_model_tool_loop() {
    let dir = tempfile::tempdir().unwrap();
    let (tool_started_tx, tool_started_rx) = watch::channel(false);
    let (tool_release_tx, tool_release_rx) = watch::channel(false);
    let host = Arc::new(ModelHost {
        tool_started: tool_started_tx,
        tool_release: tool_release_rx,
        spawned: Mutex::new(Vec::new()),
    });
    let runner = Arc::new(HostBackgroundRunner::new(
        Arc::clone(&host) as Arc<dyn SubagentHost>
    ));
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        runner,
        Arc::new(FakeClock::new(5.0)),
        dir.path().to_path_buf(),
    ));
    let handle = registry
        .dispatch(
            Some("parent-model".to_owned()),
            vec![task("run blocking tool")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    wait_flag(tool_started_rx.clone()).await;
    let queued = registry
        .steer(Some("parent-model"), &id, "steer now")
        .unwrap();
    assert_eq!(queued["status"], json!("queued"));
    tool_release_tx.send_replace(true);
    let entry = tokio::time::timeout(Duration::from_secs(5), registry.wait_for_terminal(&id))
        .await
        .expect("child settles without sleeps");
    assert_eq!(entry["summary"], json!("saw steer"));
    assert_eq!(entry["status"], json!("completed"));
    let requests = host.spawned.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].goal, "run blocking tool");
    let transcript = handle["live_transcripts"][0].as_str().unwrap();
    let text = std::fs::read_to_string(transcript).unwrap();
    assert!(
        text.contains("block") || text.contains("saw steer"),
        "{text}"
    );
}

#[tokio::test]
async fn limits_and_depth_fail_before_background_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::new(ImmediateRunner {
            limits: DelegationLimits {
                max_spawn_depth: 1,
                max_concurrent_children: 2,
                ..DelegationLimits::default()
            },
            requests: Mutex::new(Vec::new()),
            summary: "ok".to_owned(),
        }),
        Arc::new(FakeClock::new(1.0)),
        dir.path().to_path_buf(),
    ));
    let error = registry
        .dispatch(
            Some("parent".to_owned()),
            vec![task("a"), task("b"), task("c")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap_err();
    assert!(error.contains("Too many tasks: 3"), "{error}");
}

struct RetryThenAcceptDelivery {
    attempts: AtomicUsize,
    accepted: Mutex<Vec<Value>>,
}

impl RetryThenAcceptDelivery {
    fn new() -> Self {
        Self {
            attempts: AtomicUsize::new(0),
            accepted: Mutex::new(Vec::new()),
        }
    }

    fn accepted(&self) -> Vec<Value> {
        self.accepted.lock().unwrap().clone()
    }
}

impl CompletionDelivery for RetryThenAcceptDelivery {
    fn deliver(&self, event: Value) {
        self.accepted.lock().unwrap().push(event);
    }

    fn deliver_event(&self, event: Value) -> DeliveryOutcome {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        if attempt == 0 {
            DeliveryOutcome::Retry
        } else {
            self.accepted.lock().unwrap().push(event);
            DeliveryOutcome::Accepted
        }
    }
}

#[tokio::test]
async fn durable_completion_claim_retry_and_restart_replay_ack() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::default());
    let first_delivery = Arc::new(RetryThenAcceptDelivery::new());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::new(ImmediateRunner::new("durable completion")),
            Arc::new(FakeClock::new(100.0)),
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&first_delivery) as Arc<dyn CompletionDelivery>)
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let handle = registry
        .dispatch(
            Some("parent-durable".to_owned()),
            vec![task("deliver durably")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let delegation_id = handle["delegation_id"].as_str().unwrap().to_owned();
    let entry = registry.wait_for_terminal(&id).await;
    assert_eq!(entry["status"], json!("completed"));
    assert!(first_delivery.accepted().is_empty());
    let pending = registry.completion_record(&delegation_id).unwrap();
    assert_eq!(pending.delivery_state, "pending");
    assert_eq!(pending.delivery_attempts, 1);
    assert!(pending.claim_id.is_none());
    assert_eq!(journal.completions().len(), 1);
    assert!(!registry.complete_completion_delivery(&delegation_id, "bogus"));

    // A fresh registry after restart replays the pending durable row and acknowledges it.
    let second_delivery = Arc::new(RetryThenAcceptDelivery::new());
    second_delivery.attempts.store(1, Ordering::Relaxed);
    let restarted = BackgroundSubagentRegistry::new(
        Arc::new(ImmediateRunner::new("unused")),
        Arc::new(FakeClock::new(120.0)),
        dir.path().to_path_buf(),
    )
    .with_delivery(Arc::clone(&second_delivery) as Arc<dyn CompletionDelivery>)
    .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>);
    assert_eq!(
        restarted.replay_pending_completions(),
        vec![delegation_id.clone()]
    );
    let accepted = second_delivery.accepted();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["delegation_id"], json!(delegation_id));
    let delivered = restarted.completion_record(&delegation_id).unwrap();
    assert_eq!(delivered.delivery_state, "delivered");
    assert_eq!(delivered.delivery_attempts, 2);
    assert!(delivered.delivered_at.is_some());
    assert!(!restarted.claim_completion_delivery(&delegation_id, "claim-after-delivered"));
}

struct BatchGateRunner {
    release: watch::Receiver<bool>,
}

#[async_trait]
impl BackgroundSubagentRunner for BatchGateRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request
            .activity
            .set_child_session_id(&format!("child-{}", request.task_index));
        if request.task_index == 0 {
            return Ok(json!({
                "task_index": 0,
                "status": "failed",
                "summary": null,
                "error": "Bearer abcdefghijklmnop child failed",
                "exit_reason": "error",
                "model": "fake-model",
            }));
        }
        let mut release = self.release.clone();
        let _ = release.wait_for(|value| *value).await;
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": "slow sibling done",
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn early_per_task_failure_notice_is_interim_and_not_durable_completion() {
    let dir = tempfile::tempdir().unwrap();
    let delivery = Arc::new(RecordingDelivery::new());
    let journal = Arc::new(MemoryJournal::default());
    let (release_tx, release_rx) = watch::channel(false);
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::new(BatchGateRunner {
                release: release_rx,
            }),
            Arc::new(FakeClock::new(50.0)),
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>)
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let handle = registry
        .dispatch(
            Some("parent-batch-failure".to_owned()),
            vec![task("failing child"), task("slow sibling")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let delegation_id = handle["delegation_id"].as_str().unwrap().to_owned();
    let first_id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let second_id = handle["subagent_ids"][1].as_str().unwrap().to_owned();
    let failed = registry.wait_for_terminal(&first_id).await;
    assert_eq!(failed["status"], json!("failed"));
    let events = delivery.events();
    assert_eq!(events.len(), 1, "{events:?}");
    let notice = &events[0];
    assert_eq!(notice["task_failure_notice"], json!(true));
    assert_eq!(notice["status"], json!("running"));
    assert_eq!(notice["delegation_id"], json!(delegation_id));
    assert_eq!(notice["n_tasks"], json!(2));
    assert_eq!(notice["results"][0]["task_index"], json!(0));
    assert!(
        !notice["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("abcdefghijklmnop")
    );
    // Interim notice never created a durable completion row.
    assert!(
        registry
            .completion_record(&delegation_id)
            .as_ref()
            .is_none_or(|record| !record.is_pending())
    );
    assert!(journal.completions().is_empty());

    release_tx.send_replace(true);
    let _ = registry.wait_for_terminal(&second_id).await;
    let events = delivery.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[1].get("task_failure_notice").is_none());
    assert_eq!(events[1]["is_batch"], json!(true));
    assert_eq!(
        events[1]["results"][1]["summary"],
        json!("slow sibling done")
    );
    let durable = registry.completion_record(&delegation_id).unwrap();
    assert!(durable.event.get("task_failure_notice").is_none());
    assert_eq!(durable.delivery_state, "delivered");
}

struct StuckRunner {
    started: watch::Sender<bool>,
    release: watch::Receiver<bool>,
    activity: Mutex<Option<Arc<BackgroundChildActivity>>>,
}

#[async_trait]
impl BackgroundSubagentRunner for StuckRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request.activity.set_child_session_id("child-stuck");
        *self.activity.lock().unwrap() = Some(Arc::clone(&request.activity));
        self.started.send_replace(true);
        let mut release = self.release.clone();
        let _ = release.wait_for(|value| *value).await;
        Ok(json!({
            "task_index": request.task_index,
            "status": "completed",
            "summary": "late return ignored",
            "exit_reason": "completed",
            "model": "fake-model",
        }))
    }
}

#[tokio::test]
async fn stale_runner_sweep_tracks_heartbeat_marks_stalling_and_force_finalizes() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(100.0));
    let (started_tx, started_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    let runner = Arc::new(StuckRunner {
        started: started_tx,
        release: release_rx,
        activity: Mutex::new(None),
    });
    let delivery = Arc::new(RecordingDelivery::new());
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::clone(&clock) as Arc<dyn hermes_runtime::clock::Clock>,
            dir.path().to_path_buf(),
        )
        .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>)
        .with_stall_config(StallConfig {
            idle_seconds: 10.0,
            in_tool_seconds: 20.0,
            grace_seconds: 5.0,
        }),
    );
    let handle = registry
        .dispatch(
            Some("parent-stall".to_owned()),
            vec![task("wedged child")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    wait_flag(started_rx).await;

    clock.advance(7.0);
    assert!(registry.sweep_stalled().newly_stalling.is_empty());
    let activity = runner.activity.lock().unwrap().clone().unwrap();
    activity.touch();
    clock.advance(4.0);
    // A heartbeat refreshes progress instead of counting toward the quiet threshold.
    assert!(registry.sweep_stalled().newly_stalling.is_empty());
    clock.advance(9.0);
    assert!(registry.sweep_stalled().newly_stalling.is_empty());
    clock.advance(2.0);
    let report = registry.sweep_stalled();
    assert_eq!(report.newly_stalling, vec![id.clone()]);
    let listed = registry.list(Some("parent-stall"));
    let entry = &listed["subagents"][0];
    assert_eq!(entry["status"], json!("stalling"));
    assert_eq!(entry["stall_phase"], json!("idle"));
    assert_eq!(entry["stall_threshold_seconds"], json!(10.0));
    assert!(entry["seconds_since_progress"].as_f64().unwrap() >= 11.0);

    clock.advance(4.0);
    assert!(registry.sweep_stalled().force_finalized.is_empty());
    clock.advance(2.0);
    let report = registry.sweep_stalled();
    assert_eq!(report.force_finalized, vec![id.clone()]);
    let terminal = registry.wait_for_terminal(&id).await;
    assert_eq!(terminal["status"], json!("stalled"));
    assert_eq!(terminal["exit_reason"], json!("stalled"));
    assert_eq!(terminal["stall_phase"], json!("idle"));
    assert_eq!(terminal["stall_grace_seconds"], json!(5.0));
    let event = delivery.last().unwrap();
    assert_eq!(event["status"], json!("stalled"));
    let delegation_id = handle["delegation_id"].as_str().unwrap().to_owned();
    let durable = registry.completion_record(&delegation_id).unwrap();
    assert_eq!(durable.delivery_state, "delivered");
    assert_eq!(durable.event["status"], json!("stalled"));
    release_tx.send_replace(true);
}

struct InterruptibleRunner {
    started: watch::Sender<bool>,
}

#[async_trait]
impl BackgroundSubagentRunner for InterruptibleRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request.activity.set_child_session_id("child-auto");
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
async fn restart_auto_resume_scheduler_continues_persisted_resumable_records_and_gives_up() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::default());
    let first_runner = Arc::new(InterruptibleRunner {
        started: watch::channel(false).0,
    });
    let registry = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&first_runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::new(FakeClock::new(100.0)),
            dir.path().to_path_buf(),
        )
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
    );
    let mut started = first_runner.started.subscribe();
    let handle = registry
        .dispatch(
            Some("parent-auto".to_owned()),
            vec![task("resume after restart")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    let _ = started.wait_for(|value| *value).await;
    assert_eq!(registry.mark_resumable_shutdown(), 1);
    let _ = registry.wait_for_terminal(&id).await;
    let persisted = journal.load(&id).expect("resumable record");
    assert!(persisted.resumable);
    assert!(persisted.resume.is_some());
    assert_eq!(persisted.status, "interrupted");

    let restarted_runner = Arc::new(ImmediateRunner::new("auto resumed"));
    let restarted_delivery = Arc::new(RecordingDelivery::new());
    let restarted = Arc::new(
        BackgroundSubagentRegistry::new(
            Arc::clone(&restarted_runner) as Arc<dyn BackgroundSubagentRunner>,
            Arc::new(FakeClock::new(200.0)),
            dir.path().to_path_buf(),
        )
        .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>)
        .with_delivery(Arc::clone(&restarted_delivery) as Arc<dyn CompletionDelivery>)
        .with_auto_resume_policy(AutoResumePolicy::enabled()),
    );
    // Disabled policy would not schedule; enabled policy resumes and counts the attempt.
    let report = restarted.auto_resume_tick();
    assert_eq!(report.resumed, vec![id.clone()]);
    let resumed = restarted.wait_for_terminal(&id).await;
    assert_eq!(resumed["summary"], json!("auto resumed"));
    let requests = restarted_runner.requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        vec![(
            id.clone(),
            Some("child-auto".to_owned()),
            AUTO_RESUME_MESSAGE.to_owned()
        )]
    );
    let latest = journal.load(&id).unwrap();
    assert_eq!(latest.auto_attempts, 1);
    assert_eq!(latest.status, "completed");

    // Record whose automatic attempts are spent converges to one failed completion.
    let spent = SubagentStatusRecord {
        subagent_id: "sa-0-spent".to_owned(),
        delegation_id: "deleg_spent".to_owned(),
        task_index: 0,
        parent_session_id: Some("parent-auto".to_owned()),
        child_session_id: Some("child-spent".to_owned()),
        goal: "spent child".to_owned(),
        model: Some("fake-model".to_owned()),
        depth: 1,
        status: "interrupted".to_owned(),
        exit_reason: Some("interrupted".to_owned()),
        started_at: 100.0,
        updated_at: 101.0,
        completed_at: Some(101.0),
        live_transcript: None,
        transcript_tail: None,
        summary: None,
        error: None,
        resume: Some(hermes_runtime::subagent::BackgroundResumeSpec {
            subagent_id: "sa-0-spent".to_owned(),
            child_session_id: "child-spent".to_owned(),
            task_index: 0,
            goal: "spent child".to_owned(),
            context: None,
            model: Some("fake-model".to_owned()),
            output_schema: None,
            images: Vec::new(),
        }),
        missed_steer: None,
        root: None,
        resumable: true,
        auto_attempts: 2,
        first_stopped_at: Some(100.0),
    };
    journal.record(&spent);
    let gave_up = restarted.auto_resume_tick();
    assert_eq!(gave_up.gave_up, vec!["sa-0-spent".to_owned()]);
    let events = restarted_delivery.events();
    let last = events.last().unwrap();
    assert_eq!(last["status"], json!("failed"));
    assert!(
        last["error"]
            .as_str()
            .unwrap()
            .contains("automatic resume gave up")
    );
    let spent_latest = journal.load("sa-0-spent").unwrap();
    assert!(!spent_latest.resumable);
    assert_eq!(spent_latest.status, "failed");
}
