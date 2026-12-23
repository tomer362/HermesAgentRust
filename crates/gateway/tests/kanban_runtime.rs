use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use hermes_gateway::kanban_dispatch::{
    DispatchSettings, KanbanWorkerRunner, WorkerSpawnOutcome, WorkerSpawnRequest,
    dispatch_lock_path, dispatch_tick,
};
use hermes_gateway::kanban_notify::{NotifySettings, NotifyState, notifier_tick};
use hermes_sqlite::{CompleteInput, KanbanActor, KanbanStore, NewNotifySub, NewTask};
use hermes_tools::messaging::{
    AgentDelivery, ArtifactDelivery, PlatformMessenger, ReactionReceipt,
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
    fail: AtomicBool,
    fail_uploads: AtomicBool,
    attempts: AtomicUsize,
}

impl FakeMessenger {
    fn new() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            uploads: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
            fail_uploads: AtomicBool::new(false),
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
}
