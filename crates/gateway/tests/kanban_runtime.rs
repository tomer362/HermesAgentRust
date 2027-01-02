use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use hermes_gateway::kanban_dispatch::{
    DispatchSettings, KanbanWorkerRunner, WorkerSpawnOutcome, WorkerSpawnRequest,
    dispatch_lock_path, dispatch_tick,
};
use hermes_gateway::kanban_notify::{
    NotifySettings, NotifyState, notifier_tick, notifier_tick_multi, safe_review_reason,
};
use hermes_sqlite::{CompleteInput, KanbanActor, KanbanStore, NewNotifySub, NewTask};
use hermes_tools::messaging::{
    AgentDelivery, ArtifactDelivery, KanbanWakeRequest, PlatformMessenger, ReactionReceipt,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn open_store() -> (TempDir, KanbanStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    (dir, store)
}

fn task(title: &str, assignee: &str) -> NewTask {
    NewTask {
        title: title.to_owned(),
        assignee: assignee.to_owned(),
        body: Some("work body".to_owned()),
        ..NewTask::default()
    }
}

struct FakeRunner {
    calls: Mutex<Vec<WorkerSpawnRequest>>,
    fail: AtomicBool,
    pid: i64,
}

impl FakeRunner {
    fn new(pid: i64) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
            pid,
        }
    }

    fn calls(&self) -> Vec<WorkerSpawnRequest> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl KanbanWorkerRunner for FakeRunner {
    async fn spawn(&self, request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String> {
        self.calls.lock().unwrap().push(request);
        if self.fail.load(Ordering::SeqCst) {
            Err("simulated spawn failure".to_owned())
        } else {
            Ok(WorkerSpawnOutcome {
                pid: Some(self.pid),
            })
        }
    }
}

struct FailRunner;

#[async_trait]
impl KanbanWorkerRunner for FailRunner {
    async fn spawn(&self, _request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String> {
        Err("simulated spawn failure".to_owned())
    }
}

#[tokio::test]
async fn dispatcher_claims_and_hands_off_prompt_and_env_then_recovers_stale() {
    let (dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task("default", &actor, task("ship it", "worker"))
        .unwrap()
        .task;
    let runner = FakeRunner::new(4242);
    let settings = DispatchSettings {
        claim_ttl_seconds: 10,
        failure_limit: 2,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick(&store, &runner, &settings, 1000)
        .await
        .unwrap();
    assert_eq!(report.spawned.len(), 1, "{report:?}");
    assert_eq!(report.spawned[0].0, created.id);
    assert_eq!(report.spawned[0].1, "worker");
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    let handoff = &calls[0];
    assert_eq!(handoff.board, "default");
    assert_eq!(handoff.task.id, created.id);
    assert!(handoff.run_id.is_some());
    assert!(
        handoff
            .claim_lock
            .as_deref()
            .unwrap()
            .starts_with("dispatcher:")
    );
    assert!(handoff.workspace.exists());
    assert!(handoff.prompt.contains("ship it"));
    assert!(handoff.prompt.contains("work body"));
    assert!(handoff.prompt.contains("kanban_complete"));
    assert_eq!(handoff.env["HERMES_KANBAN_TASK"], created.id);
    assert_eq!(handoff.env["HERMES_KANBAN_BOARD"], "default");
    assert_eq!(handoff.env["HERMES_SESSION_SOURCE"], "kanban");
    assert_eq!(
        handoff.env["HERMES_KANBAN_WORKSPACE"],
        handoff.workspace.to_string_lossy()
    );
    assert_eq!(
        handoff.env["HERMES_KANBAN_DB"],
        store.path().to_string_lossy()
    );
    let running = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(running.status, "running");
    assert_eq!(running.claim_lock.as_deref(), handoff.claim_lock.as_deref());
    let spawned = store
        .list_events("default", &created.id)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "spawned")
        .unwrap();
    assert_eq!(spawned.payload.as_ref().unwrap()["worker_pid"], 4242);
    assert_eq!(
        spawned.payload.as_ref().unwrap()["workspace_path"].as_str(),
        Some(handoff.workspace.to_string_lossy().as_ref())
    );

    // A concurrent tick with no budget left does not double-spawn.
    let capped = DispatchSettings {
        max_spawn: Some(1),
        ..settings.clone()
    };
    let second = dispatch_tick(&store, &runner, &capped, 1001).await.unwrap();
    assert!(second.spawned.is_empty());
    assert_eq!(runner.calls().len(), 1);

    // At expiry the stale claim is recovered and the ready card respawned with a new run.
    let third = dispatch_tick(&store, &runner, &settings, 1010)
        .await
        .unwrap();
    assert_eq!(third.reclaimed, vec![created.id.clone()]);
    assert_eq!(third.spawned.len(), 1);
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].run_id, calls[1].run_id);
    let runs = store.list_runs("default", &created.id).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].outcome.as_deref(), Some("reclaimed"));
    let _ = dir;
}

#[tokio::test]
async fn dispatcher_books_spawn_failures_and_auto_blocks_at_limit() {
    let (_dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task("default", &actor, task("fragile", "worker"))
        .unwrap()
        .task;
    let settings = DispatchSettings {
        failure_limit: 2,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick(&store, &FailRunner, &settings, 2000)
        .await
        .unwrap();
    assert_eq!(report.failed_spawns.len(), 1);
    assert!(report.auto_blocked.is_empty());
    let after_first = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(after_first.status, "ready");
    assert!(
        store
            .list_events("default", &created.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "spawn_failed")
    );
    let report = dispatch_tick(&store, &FailRunner, &settings, 2001)
        .await
        .unwrap();
    assert_eq!(report.auto_blocked, vec![created.id.clone()]);
    let blocked = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(blocked.status, "blocked");
    let events = store.list_events("default", &created.id).unwrap();
    assert!(events.iter().any(|event| event.kind == "gave_up"));
    // Blocked cards are not redispatched.
    let report = dispatch_tick(&store, &FailRunner, &settings, 2002)
        .await
        .unwrap();
    assert!(report.failed_spawns.is_empty());
}

#[tokio::test]
async fn dispatcher_honors_single_writer_lock_and_dry_run_planning() {
    let (_dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let ready = store
        .create_task("default", &actor, task("ready", "worker"))
        .unwrap()
        .task;
    let review = store
        .create_task("default", &actor, task("review", "worker"))
        .unwrap()
        .task;
    let run = store
        .claim_task_at("default", &review.id, "worker", "lock-r", Some(60), 1)
        .unwrap();
    let worker = KanbanActor::worker("worker", &review.id, Some(run.id), None);
    store
        .request_review(
            "default",
            &worker,
            &review.id,
            hermes_sqlite::ReviewInput {
                summary: "ready".to_owned(),
                metadata: None,
                reviewer: Some("worker".to_owned()),
            },
            Some(run.id),
        )
        .unwrap();

    // Hold the board dispatch lock: tick is skipped with no DB writes/spawns.
    let lock_path = dispatch_lock_path(store.path());
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    let runner = FakeRunner::new(1);
    let report = dispatch_tick(&store, &runner, &DispatchSettings::default(), 3000)
        .await
        .unwrap();
    assert!(report.skipped_locked);
    assert!(report.spawned.is_empty());
    assert!(runner.calls().is_empty());
    drop(lock_file);

    // Dry run plans both lanes without claiming; review toggle excludes review lane.
    let dry = DispatchSettings {
        dry_run: true,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick(&store, &runner, &dry, 3001).await.unwrap();
    assert!(!report.skipped_locked);
    assert_eq!(report.planned.len(), 2);
    assert!(report.planned.iter().any(|(id, _)| id == &ready.id));
    assert!(report.planned.iter().any(|(id, _)| id == &review.id));
    assert_eq!(
        store
            .task_for_dispatch("default", &ready.id)
            .unwrap()
            .status,
        "ready"
    );
    let dry_no_review = DispatchSettings {
        dry_run: true,
        review_dispatch: false,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick(&store, &runner, &dry_no_review, 3002)
        .await
        .unwrap();
    assert_eq!(report.planned.len(), 1);
    assert_eq!(report.planned[0].0, ready.id);
    assert!(runner.calls().is_empty());
}

type SentNotification = (String, String, Option<String>, String, Option<Value>);

struct FakeMessenger {
    sent: Mutex<Vec<SentNotification>>,
    uploads: Mutex<Vec<(String, String, String)>>,
    wakes: Mutex<Vec<KanbanWakeRequest>>,
    fail: AtomicBool,
    fail_uploads: AtomicBool,
    fail_wakes: AtomicBool,
    push: AtomicBool,
    attempts: AtomicUsize,
}

impl FakeMessenger {
    fn new() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            uploads: Mutex::new(Vec::new()),
            wakes: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
            fail_uploads: AtomicBool::new(false),
            fail_wakes: AtomicBool::new(false),
            push: AtomicBool::new(true),
            attempts: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PlatformMessenger for FakeMessenger {
    async fn send_agent_message(
        &self,
        target: &str,
        body: &str,
        _expects_reply: bool,
    ) -> Result<AgentDelivery, String> {
        Ok(AgentDelivery {
            target: target.to_owned(),
            platform: Some("telegram".to_owned()),
            chat_id: Some("1".to_owned()),
            message_id: Some(body.to_owned()),
        })
    }

    async fn react(
        &self,
        platform: &str,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<ReactionReceipt, String> {
        Ok(ReactionReceipt {
            platform: platform.to_owned(),
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            emoji: emoji.to_owned(),
            removed: emoji.is_empty(),
        })
    }

    async fn send_notification(
        &self,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        body: &str,
        metadata: Option<&Value>,
    ) -> Result<AgentDelivery, String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("platform rejected notification".to_owned());
        }
        self.sent.lock().unwrap().push((
            platform.to_owned(),
            chat_id.to_owned(),
            thread_id.map(str::to_owned),
            body.to_owned(),
            metadata.cloned(),
        ));
        Ok(AgentDelivery {
            target: format!("{platform}:{chat_id}"),
            platform: Some(platform.to_owned()),
            chat_id: Some(chat_id.to_owned()),
            message_id: Some("m-1".to_owned()),
        })
    }

    async fn upload_artifact(
        &self,
        platform: &str,
        chat_id: &str,
        _thread_id: Option<&str>,
        path: &Path,
        _metadata: Option<&Value>,
    ) -> Result<ArtifactDelivery, String> {
        if self.fail_uploads.load(Ordering::SeqCst) {
            return Err("upload rejected".to_owned());
        }
        self.uploads.lock().unwrap().push((
            platform.to_owned(),
            chat_id.to_owned(),
            path.to_string_lossy().into_owned(),
        ));
        Ok(ArtifactDelivery {
            target: format!("{platform}:{chat_id}"),
            platform: Some(platform.to_owned()),
            chat_id: Some(chat_id.to_owned()),
            path: path.to_string_lossy().into_owned(),
            message_id: Some("a-1".to_owned()),
        })
    }

    fn supports_push(&self, _platform: &str) -> bool {
        self.push.load(Ordering::SeqCst)
    }

    async fn wake_session(&self, request: KanbanWakeRequest) -> Result<(), String> {
        if self.fail_wakes.load(Ordering::SeqCst) {
            return Err("wake queue busy".to_owned());
        }
        self.wakes.lock().unwrap().push(request);
        Ok(())
    }
}

#[tokio::test]
async fn notifier_delivers_pings_uploads_artifacts_and_advances_cursor() {
    let (dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task("default", &actor, task("notify", "worker"))
        .unwrap()
        .task;
    let sub = store
        .add_notify_sub(&NewNotifySub {
            task_id: created.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-7".to_owned()),
            delivery_metadata: Some(json!({"chat_type": "dm", "chat_id": "chat-1"})),
            ..NewNotifySub::default()
        })
        .unwrap();
    let artifact = dir.path().join("report.txt");
    fs::write(&artifact, b"artifact body").unwrap();
    store
        .complete_task(
            "default",
            &actor,
            &created.id,
            CompleteInput {
                summary: Some("finished cleanly".to_owned()),
                result: None,
                metadata: Some(json!({"artifacts": [artifact.to_string_lossy()]})),
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    let messenger = FakeMessenger::new();
    let mut state = NotifyState::default();
    let settings = NotifySettings::default();
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 10)
        .await
        .unwrap();
    assert_eq!(report.claimed_subscriptions, 1);
    assert_eq!(report.claimed_events, 1);
    assert_eq!(report.delivered, 1);
    assert_eq!(report.uploaded_artifacts, 1);
    assert_eq!(report.failed, 0);
    {
        let sent = messenger.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "telegram");
        assert_eq!(sent[0].1, "chat-1");
        assert_eq!(sent[0].2.as_deref(), Some("topic-7"));
        assert!(sent[0].3.contains(&created.id));
        assert!(sent[0].3.contains("completed"));
        assert!(sent[0].3.contains("finished cleanly"));
        assert_eq!(sent[0].4.as_ref().unwrap()["chat_type"], "dm");
    }
    {
        let uploads = messenger.uploads.lock().unwrap();
        assert_eq!(uploads.len(), 1);
        assert_eq!(
            uploads[0].2,
            fs::canonicalize(&artifact).unwrap().to_string_lossy()
        );
    }
    // Cursor is now at the completed event id; another tick delivers nothing.
    let cursor = store
        .notify_cursor(&created.id, "telegram", "chat-1", Some("topic-7"))
        .unwrap()
        .unwrap();
    assert!(cursor > sub.last_event_id);
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 11)
        .await
        .unwrap();
    assert_eq!(report.delivered, 0);
    assert_eq!(report.claimed_subscriptions, 0);
}

#[tokio::test]
async fn notifier_rewinds_on_failure_and_drops_dead_subscription() {
    let (_dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task("default", &actor, task("blocked", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: created.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .block_task(
            "default",
            &actor,
            &created.id,
            Some("need owner input"),
            Some("needs_input"),
            None,
        )
        .unwrap();
    let messenger = FakeMessenger::new();
    messenger.fail.store(true, Ordering::SeqCst);
    let mut state = NotifyState::default();
    let settings = NotifySettings {
        max_send_failures: 2,
        ..NotifySettings::default()
    };
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 20)
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(report.delivered, 0);
    let (_, unseen) = store
        .unseen_events_for_sub(&created.id, "telegram", "chat-1", None, Some(&["blocked"]))
        .unwrap();
    assert_eq!(unseen.len(), 1, "failed delivery rewinds claim for retry");
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 21)
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(report.dropped_subscriptions, 1);
    assert_eq!(messenger.attempts.load(Ordering::SeqCst), 2);
    assert!(store.list_notify_subs(None, None, true).unwrap().is_empty());

    // Recovered platform delivers and removes subscription when task is archived.
    let archived_task = store
        .create_task("default", &actor, task("archive me", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: archived_task.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-2".to_owned(),
            ..NewNotifySub::default()
        })
        .unwrap();
    let connection = rusqlite::Connection::open(store.path()).unwrap();
    connection
        .execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            [&archived_task.id],
        )
        .unwrap();
    drop(connection);
    store
        .record_event(
            "default",
            &archived_task.id,
            None,
            "archived",
            Some(json!({})),
        )
        .unwrap();
    let recovered = FakeMessenger::new();
    let report = notifier_tick(&store, &recovered, &settings, &mut state, 22)
        .await
        .unwrap();
    assert_eq!(report.claimed_subscriptions, 1);
    assert_eq!(report.delivered, 0, "archived is claimed silently");
    assert!(store.list_notify_subs(None, None, true).unwrap().is_empty());
}

#[tokio::test]
async fn gateway_messenger_routes_notifications_and_artifact_uploads_to_platform() {
    use hermes_gateway::messaging::GatewayMessenger;
    use hermes_gateway::platform::{
        MediaAttachment, Platform, PlatformCapabilities, PlatformId, SendResult,
    };

    struct FakePlatform {
        sent: Mutex<Vec<(String, String, Option<Value>)>>,
        media: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl Platform for FakePlatform {
        fn id(&self) -> PlatformId {
            PlatformId::new("telegram")
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                supports_media: true,
                ..PlatformCapabilities::default()
            }
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            chat_id: &str,
            content: &str,
            _reply_to: Option<&str>,
            metadata: Option<&Value>,
        ) -> SendResult {
            self.sent.lock().unwrap().push((
                chat_id.to_owned(),
                content.to_owned(),
                metadata.cloned(),
            ));
            SendResult::ok(Some("m-1".to_owned()))
        }
        async fn send_media(
            &self,
            chat_id: &str,
            media: &MediaAttachment,
            _caption: Option<&str>,
        ) -> SendResult {
            self.media
                .lock()
                .unwrap()
                .push((chat_id.to_owned(), media.location.clone()));
            SendResult::ok(Some("a-1".to_owned()))
        }
    }

    let messenger = GatewayMessenger::new();
    let platform = std::sync::Arc::new(FakePlatform {
        sent: Mutex::new(Vec::new()),
        media: Mutex::new(Vec::new()),
    });
    messenger.register(platform.clone());
    let delivery = messenger
        .send_notification(
            "telegram",
            "chat-1",
            Some("topic-7"),
            "notification body",
            Some(&json!({"chat_type": "dm"})),
        )
        .await
        .unwrap();
    assert_eq!(delivery.platform.as_deref(), Some("telegram"));
    {
        let sent = platform.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "chat-1");
        assert_eq!(sent[0].1, "notification body");
        let metadata = sent[0].2.as_ref().unwrap();
        assert_eq!(metadata["thread_id"], "topic-7");
        assert_eq!(metadata["chat_type"], "dm");
    }
    let temp = tempfile::tempdir().unwrap();
    let artifact = temp.path().join("report.txt");
    fs::write(&artifact, b"bytes").unwrap();
    let uploaded = messenger
        .upload_artifact("telegram", "chat-1", Some("topic-7"), &artifact, None)
        .await
        .unwrap();
    assert_eq!(uploaded.message_id.as_deref(), Some("a-1"));
    {
        let media = platform.media.lock().unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].0, "chat-1");
        assert_eq!(
            media[0].1,
            fs::canonicalize(&artifact).unwrap().to_string_lossy()
        );
    }
    // Image artifacts take the batch path; other files upload individually.
    let image_one = temp.path().join("one.png");
    let image_two = temp.path().join("two.png");
    fs::write(&image_one, b"png-one").unwrap();
    fs::write(&image_two, b"png-two").unwrap();
    let batch = messenger
        .upload_artifacts(
            "telegram",
            "chat-1",
            Some("topic-7"),
            &[image_one.clone(), artifact.clone(), image_two.clone()],
            Some(&json!({"thread_id": "topic-7"})),
        )
        .await;
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(Result::is_ok), "{batch:?}");
    {
        let media = platform.media.lock().unwrap();
        assert_eq!(media.len(), 4, "two batch images plus one document");
        assert!(media.iter().skip(1).any(|(_, location)| {
            location == &fs::canonicalize(&image_one).unwrap().to_string_lossy()
        }));
    }
    // Production wake fallback delivers the synthetic wake through the chat route.
    let before = platform.sent.lock().unwrap().len();
    messenger
        .wake_session(KanbanWakeRequest {
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-7".to_owned()),
            session_key: "sess".to_owned(),
            text: "synthetic wake".to_owned(),
            task_id: "t-1".to_owned(),
            board: "default".to_owned(),
            ..KanbanWakeRequest::default()
        })
        .await
        .unwrap();
    let sent = platform.sent.lock().unwrap();
    assert_eq!(sent.len(), before + 1);
    assert_eq!(sent.last().unwrap().1, "synthetic wake");
}

#[tokio::test]
async fn notifier_wakes_sessions_splits_diagnostics_and_checkpoints_pings() {
    let (_dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task(
            "default",
            &actor,
            NewTask {
                title: "wake me".to_owned(),
                assignee: "worker".to_owned(),
                session_id: Some("sess-1".to_owned()),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: created.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-2".to_owned()),
            delivery_mode: Some("notify+wake".to_owned()),
            delivery_metadata: Some(json!({"chat_type": "dm", "parent_chat_id": "parent-1"})),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &created.id,
            None,
            "completed",
            Some(json!({"summary": "finished cleanly", "status": "done"})),
        )
        .unwrap();
    store
        .record_event(
            "default",
            &created.id,
            None,
            "crashed",
            Some(json!({"pid": 9})),
        )
        .unwrap();
    let messenger = FakeMessenger::new();
    let mut state = NotifyState::default();
    let settings = NotifySettings {
        suppressed_warning_platforms: vec!["telegram".to_owned()],
        ..NotifySettings::default()
    };
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 50)
        .await
        .unwrap();
    assert_eq!(report.delivered, 1, "completed ping delivered");
    assert_eq!(
        report.suppressed_warnings, 1,
        "crashed diagnostic ping suppressed"
    );
    assert_eq!(report.wakes, 2, "diagnostic and normal wakes split");
    {
        let wakes = messenger.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 2);
        assert_eq!(wakes[0].session_key, "sess-1");
        assert_eq!(wakes[0].task_id, created.id);
        assert_eq!(wakes[0].thread_id.as_deref(), Some("topic-2"));
        assert_eq!(wakes[0].chat_type.as_deref(), Some("dm"));
        assert_eq!(wakes[0].parent_chat_id.as_deref(), Some("parent-1"));
        assert!(
            wakes
                .iter()
                .any(|wake| wake.diagnostic && wake.text.contains("crashed"))
        );
        assert!(wakes.iter().any(|wake| {
            !wake.diagnostic
                && wake.text.contains("Worker handoff: finished cleanly")
                && wake.text.contains(&created.id)
        }));
    }
    assert_eq!(
        store
            .unseen_events_for_sub(
                &created.id,
                "telegram",
                "chat-1",
                Some("topic-2"),
                Some(&["completed", "crashed"])
            )
            .unwrap()
            .1
            .len(),
        0
    );

    // Wake failure rewinds the claim, while already-delivered pings are checkpointed and not resent.
    let retry = store
        .create_task(
            "default",
            &actor,
            NewTask {
                title: "retry wake".to_owned(),
                assignee: "worker".to_owned(),
                session_id: Some("sess-2".to_owned()),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: retry.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-2".to_owned(),
            delivery_mode: Some("notify+wake".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &retry.id,
            None,
            "completed",
            Some(json!({"summary": "done once"})),
        )
        .unwrap();
    messenger.fail_wakes.store(true, Ordering::SeqCst);
    let failed = notifier_tick(&store, &messenger, &settings, &mut state, 51)
        .await
        .unwrap();
    assert_eq!(failed.delivered, 1);
    assert_eq!(failed.wake_failed, 1);
    assert_eq!(
        store
            .unseen_events_for_sub(&retry.id, "telegram", "chat-2", None, Some(&["completed"]))
            .unwrap()
            .1
            .len(),
        1,
        "failed wake rewinds cursor"
    );
    messenger.fail_wakes.store(false, Ordering::SeqCst);
    let retried = notifier_tick(&store, &messenger, &settings, &mut state, 52)
        .await
        .unwrap();
    assert_eq!(retried.delivered, 0, "checkpointed ping is not resent");
    assert_eq!(retried.wakes, 1);
    assert_eq!(
        store
            .unseen_events_for_sub(&retry.id, "telegram", "chat-2", None, Some(&["completed"]))
            .unwrap()
            .1
            .len(),
        0
    );

    // Non-push adapters use the raw chat/session key and skip doomed passive pings.
    let nonpush = store
        .create_task("default", &actor, task("non push", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: nonpush.id.clone(),
            platform: "api_server".to_owned(),
            chat_id: "raw-session".to_owned(),
            delivery_mode: Some("notify+wake".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &nonpush.id,
            None,
            "review_requested",
            Some(json!({"summary": "ready for review"})),
        )
        .unwrap();
    messenger.push.store(false, Ordering::SeqCst);
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 53)
        .await
        .unwrap();
    assert_eq!(report.delivered, 0);
    assert_eq!(report.wakes, 1);
    let wake = messenger.wakes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(wake.session_key, "raw-session");
    assert!(wake.text.contains("ready for review"));

    // Wake-only mode skips passive pings for push adapters too.
    messenger.push.store(true, Ordering::SeqCst);
    let wake_only = store
        .create_task("default", &actor, task("wake only", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: wake_only.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-3".to_owned(),
            delivery_mode: Some("wake".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &wake_only.id,
            None,
            "completed",
            Some(json!({"summary": "done"})),
        )
        .unwrap();
    let before_sent = messenger.sent.lock().unwrap().len();
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 54)
        .await
        .unwrap();
    assert_eq!(report.delivered, 0);
    assert_eq!(report.wakes, 1);
    assert_eq!(messenger.sent.lock().unwrap().len(), before_sent);
}

#[tokio::test]
async fn notifier_authorizes_multiplex_routes_and_dedupes_multi_board_stores() {
    use hermes_gateway::profile_routing::parse_profile_routes;
    let (_dir, store) = open_store();
    let actor = KanbanActor::operator("operator");
    store.create_board("beta", Some("Beta")).unwrap();
    let routes = parse_profile_routes(&json!({
        "gateway": {
            "profile_routes": [
                {"platform": "telegram", "chat_id": "chat-ops", "profile": "ops"}
            ]
        }
    }));
    let settings = NotifySettings {
        all_boards: true,
        multiplex_profiles: true,
        primary_profile: Some("default".to_owned()),
        served_profiles: vec!["default".to_owned(), "ops".to_owned(), "solo".to_owned()],
        profile_platforms: std::collections::BTreeMap::from([(
            "solo".to_owned(),
            vec!["telegram".to_owned()],
        )]),
        routes,
        active_platforms: vec!["telegram".to_owned()],
        ..NotifySettings::default()
    };

    // Authorized: routed ops profile, default owner, and a profile with its own platform adapter.
    let ok = store
        .create_task("beta", &actor, task("ops task", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: ok.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-ops".to_owned(),
            notifier_profile: Some("ops".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "beta",
            &ok.id,
            None,
            "completed",
            Some(json!({"summary": "ops done"})),
        )
        .unwrap();
    let solo = store
        .create_task("default", &actor, task("solo task", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: solo.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-solo".to_owned(),
            notifier_profile: Some("solo".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &solo.id,
            None,
            "completed",
            Some(json!({"summary": "solo done"})),
        )
        .unwrap();

    // Unauthorized: route pins chat-ops to ops, default profile does not own it.
    let wrong = store
        .create_task("default", &actor, task("wrong route", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: wrong.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-ops".to_owned(),
            notifier_profile: Some("default".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &wrong.id,
            None,
            "completed",
            Some(json!({"summary": "x"})),
        )
        .unwrap();
    // Unauthorized: unserved profile with no route and no own adapter.
    let ghost = store
        .create_task("default", &actor, task("ghost", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: ghost.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-ghost".to_owned(),
            notifier_profile: Some("ghost".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &ghost.id,
            None,
            "completed",
            Some(json!({"summary": "x"})),
        )
        .unwrap();

    let messenger = FakeMessenger::new();
    let mut state = NotifyState::default();
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 60)
        .await
        .unwrap();
    assert_eq!(report.skipped_unauthorized, 2);
    assert_eq!(report.delivered, 2, "ops beta task + solo default task");
    let bodies: Vec<String> = messenger
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|sent| sent.3.clone())
        .collect();
    assert!(bodies.iter().any(|body| body.contains("ops done")));
    assert!(bodies.iter().any(|body| body.contains("solo done")));
    assert!(!bodies.iter().any(|body| body.contains("wrong route")));

    // Same DB pinned under two slugs is polled once by the multi-board ticker.
    let dedup = store
        .create_task("beta", &actor, task("dedupe me", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: dedup.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-ops".to_owned(),
            notifier_profile: Some("ops".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "beta",
            &dedup.id,
            None,
            "completed",
            Some(json!({"summary": "only once"})),
        )
        .unwrap();
    let report = notifier_tick_multi(
        &[("default", &store), ("beta", &store)],
        &messenger,
        &settings,
        &mut state,
        61,
    )
    .await
    .unwrap();
    assert_eq!(report.delivered, 1, "duplicate DB paths are deduped");
}

#[tokio::test]
async fn notifier_redacts_review_reasons_prefilters_media_and_discovers_prose_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let allowed_dir = dir.path().join("allowed");
    let denied_dir = dir.path().join("denied");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::create_dir_all(&denied_dir).unwrap();
    let allowed = allowed_dir.join("allowed.txt");
    let denied = denied_dir.join("denied.txt");
    fs::write(&allowed, b"allowed").unwrap();
    fs::write(&denied, b"denied").unwrap();
    let policy = hermes_gateway::media::MediaPolicy::from_config(
        &format!(
            "gateway:\n  strict: true\n  trust_recent_files: false\n  media_delivery_allow_dirs: [{}]\n",
            json!(allowed_dir)
        ),
        &profile,
    );
    assert!(policy.validate(&allowed.to_string_lossy(), 0.0).is_some());
    assert!(policy.validate(&denied.to_string_lossy(), 0.0).is_none());

    let scrubbed = safe_review_reason(
        Some(
            "Token sk-1234567890abcdef1234567890abcdef at /home/alice/secret.txt and /Users/bob/private",
        ),
        160,
    );
    assert!(!scrubbed.contains("sk-1234567890abcdef"), "{scrubbed}");
    assert!(!scrubbed.contains("/home/alice"), "{scrubbed}");
    assert!(scrubbed.contains("[local path]"), "{scrubbed}");
    assert!(scrubbed.matches("[local path]").count() == 2, "{scrubbed}");

    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    let actor = KanbanActor::operator("operator");
    let created = store
        .create_task("default", &actor, task("review", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: created.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &created.id,
            None,
            "changes_requested",
            Some(json!({
                "reason": "secret sk-1234567890abcdef1234567890abcdef in /home/alice/secret.txt",
                "reviewer": "reviewer /tmp/reviewer",
                "implementer": "worker"
            })),
        )
        .unwrap();
    let messenger = FakeMessenger::new();
    let mut state = NotifyState::default();
    let settings = NotifySettings {
        media_policy: Some(policy),
        ..NotifySettings::default()
    };
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 70)
        .await
        .unwrap();
    assert_eq!(report.delivered, 1);
    {
        let sent = messenger.sent.lock().unwrap();
        let body = &sent[0].3;
        assert!(body.contains("[local path]"), "{body}");
        assert!(!body.contains("/home/alice"), "{body}");
        assert!(!body.contains("sk-1234567890"), "{body}");
        assert!(body.contains("implementer: worker"), "{body}");
    }

    let media = store
        .create_task("default", &actor, task("media", "worker"))
        .unwrap()
        .task;
    store
        .add_notify_sub(&NewNotifySub {
            task_id: media.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-2".to_owned(),
            ..NewNotifySub::default()
        })
        .unwrap();
    store
        .record_event(
            "default",
            &media.id,
            None,
            "completed",
            Some(json!({
                "summary": format!("Wrote the report to {}", allowed.display()),
                "artifacts": [allowed.display().to_string(), denied.display().to_string()]
            })),
        )
        .unwrap();
    let report = notifier_tick(&store, &messenger, &settings, &mut state, 71)
        .await
        .unwrap();
    assert_eq!(report.uploaded_artifacts, 1);
    assert_eq!(report.skipped_media, 1);
    let uploads = messenger.uploads.lock().unwrap().clone();
    assert_eq!(uploads.len(), 1);
    assert_eq!(
        uploads[0].2,
        fs::canonicalize(&allowed).unwrap().to_string_lossy()
    );
}

#[tokio::test]
async fn dispatcher_skips_cards_assigned_to_a_profile_marked_run_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles/coder");
    let worker = root.join("profiles/worker");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(&worker).unwrap();
    fs::write(profile.join("config.yaml"), "model:\n  default: fixture\n").unwrap();
    fs::write(worker.join("config.yaml"), "model:\n  default: fixture\n").unwrap();
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        root,
        "worker",
        "sandbox-plugin",
    )
    .unwrap();
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    let actor = KanbanActor::operator("operator");
    let marked = store
        .create_task("default", &actor, task("marked profile", "worker"))
        .unwrap()
        .task;
    let dev = root.join("profiles/dev");
    fs::create_dir_all(&dev).unwrap();
    fs::write(dev.join("config.yaml"), "model:\n  default: fixture\n").unwrap();
    let allowed = store
        .create_task("default", &actor, task("runs here", "dev"))
        .unwrap()
        .task;
    let runner = FakeRunner::new(4243);
    let settings = DispatchSettings {
        profile_root: Some(profile.clone()),
        ..DispatchSettings::default()
    };
    let report = dispatch_tick(&store, &runner, &settings, 1000)
        .await
        .unwrap();
    assert_eq!(report.skipped_run_elsewhere, vec![marked.id.clone()]);
    assert_eq!(report.spawned.len(), 1, "{report:?}");
    assert_eq!(report.spawned[0].0, allowed.id);
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(runner.calls()[0].task.assignee, "dev");
}
