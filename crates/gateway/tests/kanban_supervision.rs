use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use hermes_gateway::kanban_dispatch::{
    DispatchSettings, KanbanWorkerRunner, WorkerSpawnOutcome, WorkerSpawnRequest,
    dispatch_tick_with_probe,
};
use hermes_gateway::kanban_supervision::{
    TerminationOutcome, WorkerProcessProbe, respawn_guard_reason,
};
use hermes_sqlite::{CompleteInput, KanbanActor, KanbanStore, NewTask};
use tempfile::TempDir;

fn open_store() -> (TempDir, KanbanStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    (dir, store)
}

fn task(title: &str) -> NewTask {
    NewTask {
        title: title.to_owned(),
        assignee: "worker".to_owned(),
        body: Some("work body".to_owned()),
        ..NewTask::default()
    }
}

struct FakeRunner {
    calls: Mutex<Vec<WorkerSpawnRequest>>,
    pid: i64,
    fail: AtomicBool,
}

impl FakeRunner {
    fn new(pid: i64) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            pid,
            fail: AtomicBool::new(false),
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

#[derive(Default)]
struct ProbeState {
    alive: HashMap<i64, i64>,
    fingerprints: HashMap<i64, i64>,
    terminated: Vec<i64>,
    still_alive_after_terminate: bool,
}

struct FakeProbe {
    state: Mutex<ProbeState>,
}

impl FakeProbe {
    fn new() -> Self {
        Self {
            state: Mutex::new(ProbeState::default()),
        }
    }

    fn set_worker(&self, pid: i64, fingerprint: i64) {
        let mut state = self.state.lock().unwrap();
        state.fingerprints.insert(pid, fingerprint);
        state.alive.insert(pid, fingerprint);
    }

    fn set_dead(&self, pid: i64) {
        self.state.lock().unwrap().alive.remove(&pid);
    }

    fn recycle_pid(&self, pid: i64, stranger_fingerprint: i64) {
        self.state
            .lock()
            .unwrap()
            .alive
            .insert(pid, stranger_fingerprint);
    }

    fn terminated(&self) -> Vec<i64> {
        self.state.lock().unwrap().terminated.clone()
    }
}

impl WorkerProcessProbe for FakeProbe {
    fn is_alive(&self, pid: i64, fingerprint: Option<i64>) -> bool {
        let state = self.state.lock().unwrap();
        match state.alive.get(&pid) {
            Some(actual) => fingerprint.is_none_or(|expected| expected == *actual),
            None => false,
        }
    }

    fn fingerprint(&self, pid: i64) -> Option<i64> {
        self.state.lock().unwrap().fingerprints.get(&pid).copied()
    }

    fn terminate(&self, pid: i64, fingerprint: Option<i64>) -> TerminationOutcome {
        let mut state = self.state.lock().unwrap();
        state.terminated.push(pid);
        let alive = state
            .alive
            .get(&pid)
            .is_some_and(|actual| fingerprint.is_none_or(|expected| expected == *actual));
        if !alive {
            return TerminationOutcome::default();
        }
        if state.still_alive_after_terminate {
            return TerminationOutcome {
                attempted: true,
                killed: false,
                still_alive: true,
            };
        }
        state.alive.remove(&pid);
        TerminationOutcome {
            attempted: true,
            killed: true,
            still_alive: false,
        }
    }
}

#[tokio::test]
async fn supervision_extends_live_claims_grants_crash_grace_and_reaps_dead_workers() {
    let (_dir, store) = open_store();
    let created = store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            task("ship it"),
        )
        .unwrap()
        .task;
    let runner = FakeRunner::new(4242);
    let probe = FakeProbe::new();
    probe.set_worker(4242, 111);
    let settings = DispatchSettings {
        claim_ttl_seconds: 100,
        failure_limit: 2,
        extend_live_worker_claims: true,
        reap_dead_workers: true,
        crash_grace_seconds: 60,
        ..DispatchSettings::default()
    };
    let first = dispatch_tick_with_probe(&store, &runner, &settings, 1000, &probe)
        .await
        .unwrap();
    assert_eq!(first.spawned.len(), 1, "{first:?}");
    let spawned = store.list_events("default", &created.id).unwrap();
    let spawned_event = spawned
        .iter()
        .find(|event| event.kind == "spawned")
        .unwrap();
    assert_eq!(
        spawned_event.payload.as_ref().unwrap()["worker_started_at"],
        111
    );
    assert_eq!(
        store
            .task_for_dispatch("default", &created.id)
            .unwrap()
            .claim_expires,
        Some(1100)
    );

    // A dead PID inside the launch grace window is not reclaimed yet.
    probe.set_dead(4242);
    let grace = dispatch_tick_with_probe(&store, &runner, &settings, 1030, &probe)
        .await
        .unwrap();
    assert!(grace.crashed.is_empty(), "{grace:?}");
    assert_eq!(
        store
            .task_for_dispatch("default", &created.id)
            .unwrap()
            .status,
        "running"
    );

    // A live worker gets its claim extended instead of being reclaimed as stale.
    probe.set_worker(4242, 111);
    let extended = dispatch_tick_with_probe(&store, &runner, &settings, 1050, &probe)
        .await
        .unwrap();
    assert_eq!(extended.extended_claims, vec![created.id.clone()]);
    assert_eq!(
        store
            .task_for_dispatch("default", &created.id)
            .unwrap()
            .claim_expires,
        Some(1150)
    );

    // A recycled PID (different start-time fingerprint) counts as dead and is reclaimed.
    // Hold new spawns for this tick so the reclaimed card stays ready for inspection.
    probe.recycle_pid(4242, 999);
    let no_spawn = DispatchSettings {
        max_spawn: Some(0),
        ..settings.clone()
    };
    let crashed = dispatch_tick_with_probe(&store, &runner, &no_spawn, 1060, &probe)
        .await
        .unwrap();
    assert_eq!(crashed.crashed, vec![created.id.clone()]);
    let task = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(task.status, "ready");
    assert!(
        task.last_failure_error
            .as_deref()
            .unwrap()
            .contains("worker pid 4242")
    );
    let runs = store.list_runs("default", &created.id).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("crashed"));
    assert!(
        store
            .list_events("default", &created.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "crashed")
    );

    // The next spawn failure trips the failure breaker at the configured limit.
    runner.fail.store(true, Ordering::SeqCst);
    let failed = dispatch_tick_with_probe(&store, &runner, &settings, 1061, &probe)
        .await
        .unwrap();
    assert_eq!(failed.auto_blocked, vec![created.id.clone()]);
    assert_eq!(
        store
            .task_for_dispatch("default", &created.id)
            .unwrap()
            .status,
        "blocked"
    );
    assert!(
        store
            .list_events("default", &created.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "gave_up")
    );
}

#[tokio::test]
async fn supervision_enforces_max_runtime_through_fake_clock_and_probe() {
    let (_dir, store) = open_store();
    let created = store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            NewTask {
                max_runtime_seconds: Some(10),
                ..task("slow task")
            },
        )
        .unwrap()
        .task;
    let runner = FakeRunner::new(5151);
    let probe = FakeProbe::new();
    probe.set_worker(5151, 222);
    let settings = DispatchSettings {
        claim_ttl_seconds: 500,
        failure_limit: 1,
        enforce_max_runtime: true,
        ..DispatchSettings::default()
    };
    let spawned = dispatch_tick_with_probe(&store, &runner, &settings, 100, &probe)
        .await
        .unwrap();
    assert_eq!(spawned.spawned.len(), 1, "{spawned:?}");

    let early = dispatch_tick_with_probe(&store, &runner, &settings, 105, &probe)
        .await
        .unwrap();
    assert!(early.timed_out.is_empty(), "{early:?}");
    assert!(probe.terminated().is_empty());

    let timed_out = dispatch_tick_with_probe(&store, &runner, &settings, 110, &probe)
        .await
        .unwrap();
    assert_eq!(timed_out.timed_out, vec![created.id.clone()]);
    assert_eq!(timed_out.auto_blocked, vec![created.id.clone()]);
    assert_eq!(probe.terminated(), vec![5151]);
    let task = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(task.status, "blocked");
    assert!(
        task.last_failure_error
            .as_deref()
            .unwrap()
            .contains("elapsed 10s > limit 10s")
    );
    let runs = store.list_runs("default", &created.id).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("timed_out"));
    let events = store.list_events("default", &created.id).unwrap();
    assert!(events.iter().any(|event| event.kind == "timed_out"));
    assert!(events.iter().any(|event| event.kind == "gave_up"));
    // Blocked cards are not redispatched on later ticks.
    let next = dispatch_tick_with_probe(&store, &runner, &settings, 120, &probe)
        .await
        .unwrap();
    assert!(next.timed_out.is_empty());
    assert_eq!(probe.terminated().len(), 1);
}

#[tokio::test]
async fn respawn_guard_blocks_auth_blockers_recent_success_and_active_pr() {
    let (_dir, store) = open_store();
    let operator = KanbanActor::operator("operator");
    let now = chrono::Utc::now().timestamp();

    // Auth/quota failure stamp on a ready card.
    let blocked = store
        .create_task("default", &operator, task("auth blocked"))
        .unwrap()
        .task;
    let run = store
        .claim_task_at("default", &blocked.id, "worker", "lock-a", Some(60), now)
        .unwrap();
    store
        .record_spawn_failure(
            "default",
            &blocked.id,
            Some(run.id),
            "provider returned HTTP 403 forbidden",
            2,
            now,
        )
        .unwrap();
    assert_eq!(
        respawn_guard_reason(&store, "default", &blocked.id, "ready", now + 1, 300).as_deref(),
        Some("blocker_auth")
    );
    let runner = FakeRunner::new(7001);
    let settings = DispatchSettings {
        respawn_guard: true,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick_with_probe(&store, &runner, &settings, now + 2, &ProbeAllAlive)
        .await
        .unwrap();
    assert_eq!(
        report.respawn_guarded,
        vec![(blocked.id.clone(), "blocker_auth".to_owned())]
    );
    assert!(report.spawned.is_empty());
    assert!(runner.calls().is_empty());

    // Recent completed run guards a ready lane until a requeue event arrives.
    let completed = store
        .create_task("default", &operator, task("already done"))
        .unwrap()
        .task;
    store
        .complete_task(
            "default",
            &operator,
            &completed.id,
            CompleteInput {
                summary: Some("finished".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(
        respawn_guard_reason(&store, "default", &completed.id, "ready", now + 10, 300).as_deref(),
        Some("recent_success")
    );
    // Review lane skips the recent-success guard.
    assert_eq!(
        respawn_guard_reason(&store, "default", &completed.id, "review", now + 10, 300),
        None
    );

    // A recent PR comment guards the ready lane.
    let pr_task = store
        .create_task("default", &operator, task("pr task"))
        .unwrap()
        .task;
    store
        .add_comment(
            "default",
            &operator,
            &pr_task.id,
            "opened https://github.com/acme/widgets/pull/42 for review",
        )
        .unwrap();
    assert_eq!(
        respawn_guard_reason(&store, "default", &pr_task.id, "ready", now + 10, 300).as_deref(),
        Some("active_pr")
    );
}

struct ProbeAllAlive;
impl WorkerProcessProbe for ProbeAllAlive {
    fn is_alive(&self, _pid: i64, _fingerprint: Option<i64>) -> bool {
        true
    }
}
