use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use hermes_gateway::kanban_dispatch::{
    DispatchSettings, KanbanWorkerRunner, WorkerSpawnOutcome, WorkerSpawnRequest,
    dispatch_tick_with_probe,
};
use hermes_gateway::kanban_supervision::{
    KANBAN_RATE_LIMIT_EXIT_CODE, KANBAN_TERMINAL_PROVIDER_EXIT_CODE, MemoryPressure, MemorySample,
    PROTOCOL_VIOLATION_FAILURE_LIMIT, TerminationOutcome, WorkerExitKind, WorkerProcessProbe,
    classify_memory_pressure, classify_worker_exit, derive_default_max_in_progress,
    parse_worker_log_exit_code, resolve_max_in_progress, respawn_guard_reason, rotate_worker_log,
    worker_log_path,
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

#[test]
fn worker_exit_trailers_classify_protocol_rate_limit_and_terminal_provider() {
    let log = "[kanban-worker-exit] rc=75\nnoise\n[kanban-worker-exit] rc=0\n";
    assert_eq!(parse_worker_log_exit_code(log), Some(0));
    assert_eq!(parse_worker_log_exit_code("nothing here"), None);
    assert_eq!(
        parse_worker_log_exit_code("[kanban-worker-exit] rc=78  "),
        Some(78)
    );

    let protocol = classify_worker_exit(11, Some("lock-1"), Some(0));
    assert_eq!(protocol.kind, WorkerExitKind::CleanExit);
    assert!(protocol.protocol_violation);
    assert_eq!(protocol.event_kind, "protocol_violation");
    assert_eq!(protocol.outcome, "crashed");
    assert!(protocol.error.contains("protocol violation"));

    let rate = classify_worker_exit(12, Some("lock-2"), Some(KANBAN_RATE_LIMIT_EXIT_CODE));
    assert_eq!(rate.kind, WorkerExitKind::RateLimited);
    assert!(rate.rate_limited);
    assert_eq!(rate.outcome, "rate_limited");
    assert_eq!(rate.event_kind, "rate_limited");
    assert!(!rate.protocol_violation);

    let terminal =
        classify_worker_exit(13, Some("lock-3"), Some(KANBAN_TERMINAL_PROVIDER_EXIT_CODE));
    assert_eq!(terminal.kind, WorkerExitKind::TerminalProvider);
    assert!(terminal.terminal_provider);
    assert_eq!(terminal.outcome, "crashed");
    assert!(terminal.error.contains("terminal provider error"));

    let nonzero = classify_worker_exit(14, None, Some(2));
    assert_eq!(nonzero.kind, WorkerExitKind::NonzeroExit);
    assert!(nonzero.error.contains("exited with code 2"));

    let unknown = classify_worker_exit(15, None, None);
    assert_eq!(unknown.kind, WorkerExitKind::Unknown);
    assert!(unknown.error.contains("worker pid 15"));
}

#[test]
fn worker_log_rotation_shifts_generations_and_can_delete() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("task.log");
    std::fs::write(&log, b"1234567890").unwrap();
    rotate_worker_log(&log, 100, 2).unwrap();
    assert_eq!(
        std::fs::read(&log).unwrap(),
        b"1234567890",
        "below threshold untouched"
    );

    std::fs::write(&log, vec![b'a'; 120]).unwrap();
    rotate_worker_log(&log, 100, 2).unwrap();
    assert!(!log.exists());
    assert_eq!(
        std::fs::read(log.with_file_name("task.log.1"))
            .unwrap()
            .len(),
        120
    );
    assert!(!log.with_file_name("task.log.2").exists());

    std::fs::write(&log, vec![b'b'; 120]).unwrap();
    rotate_worker_log(&log, 100, 2).unwrap();
    assert_eq!(
        std::fs::read(log.with_file_name("task.log.1")).unwrap()[0],
        b'b'
    );
    assert_eq!(
        std::fs::read(log.with_file_name("task.log.2")).unwrap()[0],
        b'a'
    );

    std::fs::write(&log, vec![b'c'; 120]).unwrap();
    rotate_worker_log(&log, 100, 2).unwrap();
    assert_eq!(
        std::fs::read(log.with_file_name("task.log.1")).unwrap()[0],
        b'c'
    );
    assert_eq!(
        std::fs::read(log.with_file_name("task.log.2")).unwrap()[0],
        b'b'
    );

    std::fs::write(&log, vec![b'd'; 120]).unwrap();
    rotate_worker_log(&log, 100, 0).unwrap();
    assert!(!log.exists());

    let state = dir.path().join("state");
    let path = worker_log_path(&state.join("kanban.db"), "ops", "t-9");
    assert_eq!(
        path,
        state.join("kanban/boards/ops/logs/t-9.log"),
        "named board logs stay board-scoped"
    );
    assert_eq!(
        worker_log_path(&state.join("kanban.db"), "default", "t-9"),
        state.join("kanban/logs/t-9.log")
    );
}

#[test]
fn memory_pressure_guard_and_derived_cap_are_deterministic() {
    let gib = 1024 * 1024;
    assert_eq!(
        derive_default_max_in_progress(&MemorySample {
            mem_total_kib: Some(gib),
            mem_available_kib: None,
        }),
        Some(2)
    );
    assert_eq!(
        derive_default_max_in_progress(&MemorySample {
            mem_total_kib: Some(8 * gib),
            mem_available_kib: None,
        }),
        Some(8)
    );
    assert_eq!(
        derive_default_max_in_progress(&MemorySample {
            mem_total_kib: Some(4 * gib),
            mem_available_kib: None,
        }),
        Some(8)
    );
    assert_eq!(
        derive_default_max_in_progress(&MemorySample {
            mem_total_kib: Some(20 * gib),
            mem_available_kib: None,
        }),
        Some(8)
    );
    assert_eq!(
        derive_default_max_in_progress(&MemorySample {
            mem_total_kib: None,
            mem_available_kib: None,
        }),
        None
    );
    assert_eq!(
        resolve_max_in_progress(Some(3), &MemorySample::default()),
        Some(3)
    );

    assert_eq!(
        classify_memory_pressure(&MemorySample::default()),
        MemoryPressure::Unknown
    );
    assert_eq!(
        classify_memory_pressure(&MemorySample {
            mem_total_kib: Some(8 * gib),
            mem_available_kib: Some(10 * 1024),
        }),
        MemoryPressure::Critical
    );
    assert_eq!(
        classify_memory_pressure(&MemorySample {
            mem_total_kib: Some(8 * gib),
            mem_available_kib: Some(200 * 1024),
        }),
        MemoryPressure::Critical,
        "below 5% of total is critical even above the 64 MiB floor"
    );
    assert_eq!(
        classify_memory_pressure(&MemorySample {
            mem_total_kib: Some(gib),
            mem_available_kib: Some(100 * 1024),
        }),
        MemoryPressure::Elevated
    );
    assert_eq!(
        classify_memory_pressure(&MemorySample {
            mem_total_kib: Some(gib),
            mem_available_kib: Some(500 * 1024),
        }),
        MemoryPressure::Ok
    );
}

fn write_exit_trailer(store: &KanbanStore, task_id: &str, code: i32) {
    let path = worker_log_path(store.path(), "default", task_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("[kanban-worker-exit] rc={code}\n")).unwrap();
}

#[tokio::test]
async fn supervision_books_protocol_violation_streak_rate_limit_and_terminal_provider() {
    // Clean exit while still running = protocol violation with its own streak budget.
    let (_dir, store) = open_store();
    let created = store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            task("talk to the board"),
        )
        .unwrap()
        .task;
    let runner = FakeRunner::new(4242);
    let probe = FakeProbe::new();
    probe.set_worker(4242, 111);
    let settings = DispatchSettings {
        claim_ttl_seconds: 500,
        failure_limit: 5,
        crash_grace_seconds: 0,
        reap_dead_workers: true,
        ..DispatchSettings::default()
    };
    let first = dispatch_tick_with_probe(&store, &runner, &settings, 1000, &probe)
        .await
        .unwrap();
    assert_eq!(first.spawned.len(), 1, "{first:?}");
    write_exit_trailer(&store, &created.id, 0);
    probe.set_dead(4242);

    for attempt in 1..PROTOCOL_VIOLATION_FAILURE_LIMIT {
        let report = dispatch_tick_with_probe(&store, &runner, &settings, 1000 + attempt, &probe)
            .await
            .unwrap();
        assert_eq!(
            report.protocol_violations,
            vec![created.id.clone()],
            "{report:?}"
        );
        assert_eq!(report.crashed, vec![created.id.clone()]);
        assert!(report.auto_blocked.is_empty(), "below violation budget");
        let live = store.task_for_dispatch("default", &created.id).unwrap();
        assert_ne!(live.status, "blocked");
        assert!(
            live.last_failure_error
                .as_deref()
                .unwrap()
                .contains("protocol violation")
        );
        assert_eq!(
            store
                .protocol_violation_streak("default", &created.id)
                .unwrap(),
            attempt
        );
        // The same tick respawns the ready card after the below-budget violation.
        assert_eq!(report.spawned.len(), 1, "{report:?}");
        store
            .list_runs("default", &created.id)
            .unwrap()
            .last()
            .unwrap();
        write_exit_trailer(&store, &created.id, 0);
    }
    let tripped = dispatch_tick_with_probe(&store, &runner, &settings, 1010, &probe)
        .await
        .unwrap();
    assert_eq!(tripped.protocol_violations, vec![created.id.clone()]);
    assert_eq!(tripped.auto_blocked, vec![created.id.clone()]);
    assert!(tripped.spawned.is_empty());
    let blocked = store.task_for_dispatch("default", &created.id).unwrap();
    assert_eq!(blocked.status, "blocked");
    assert!(
        store
            .list_events("default", &created.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "gave_up")
    );

    // Rate-limited exit is requeued without counting a failure and guarded during cooldown.
    let (_dir2, store2) = open_store();
    let rate_task = store2
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            task("quota wall"),
        )
        .unwrap()
        .task;
    let runner2 = FakeRunner::new(5151);
    let probe2 = FakeProbe::new();
    probe2.set_worker(5151, 222);
    let rate_settings = DispatchSettings {
        claim_ttl_seconds: 500,
        failure_limit: 1,
        crash_grace_seconds: 0,
        reap_dead_workers: true,
        ..DispatchSettings::default()
    };
    dispatch_tick_with_probe(&store2, &runner2, &rate_settings, 2000, &probe2)
        .await
        .unwrap();
    write_exit_trailer(&store2, &rate_task.id, KANBAN_RATE_LIMIT_EXIT_CODE);
    probe2.set_dead(5151);
    let no_spawn = DispatchSettings {
        max_spawn: Some(0),
        ..rate_settings.clone()
    };
    let report = dispatch_tick_with_probe(&store2, &runner2, &no_spawn, 2001, &probe2)
        .await
        .unwrap();
    assert_eq!(report.rate_limited, vec![rate_task.id.clone()]);
    assert!(report.crashed.is_empty());
    let after = store2.task_for_dispatch("default", &rate_task.id).unwrap();
    assert_eq!(after.status, "ready");
    assert!(
        after
            .last_failure_error
            .as_deref()
            .unwrap()
            .contains("rate-limited")
    );
    let runs = store2.list_runs("default", &rate_task.id).unwrap();
    assert_eq!(
        runs.last().unwrap().outcome.as_deref(),
        Some("rate_limited")
    );
    assert_eq!(
        respawn_guard_reason(&store2, "default", &rate_task.id, "ready", 2002, 300).as_deref(),
        Some("rate_limit_cooldown")
    );

    // Terminal provider exit trips the breaker on the first occurrence.
    let (_dir3, store3) = open_store();
    let terminal = store3
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            task("revoked credential"),
        )
        .unwrap()
        .task;
    let runner3 = FakeRunner::new(6161);
    let probe3 = FakeProbe::new();
    probe3.set_worker(6161, 333);
    let terminal_settings = DispatchSettings {
        claim_ttl_seconds: 500,
        failure_limit: 5,
        crash_grace_seconds: 0,
        reap_dead_workers: true,
        ..DispatchSettings::default()
    };
    dispatch_tick_with_probe(&store3, &runner3, &terminal_settings, 3000, &probe3)
        .await
        .unwrap();
    write_exit_trailer(&store3, &terminal.id, KANBAN_TERMINAL_PROVIDER_EXIT_CODE);
    probe3.set_dead(6161);
    let report = dispatch_tick_with_probe(&store3, &runner3, &terminal_settings, 3001, &probe3)
        .await
        .unwrap();
    assert_eq!(report.crashed, vec![terminal.id.clone()]);
    assert_eq!(report.auto_blocked, vec![terminal.id.clone()]);
    let blocked = store3.task_for_dispatch("default", &terminal.id).unwrap();
    assert_eq!(blocked.status, "blocked");
    assert!(
        blocked
            .last_failure_error
            .as_deref()
            .unwrap()
            .contains("terminal provider error")
    );
}

#[tokio::test]
async fn dispatcher_applies_host_cap_memory_pressure_allowlist_and_review_skill() {
    // Host-level max_in_progress counts running workers on other boards.
    let (_dir, store) = open_store();
    let operator = KanbanActor::operator("operator");
    store.create_board("ops", Some("Ops")).unwrap();
    let ops_task = store
        .create_task("ops", &operator, task("ops busy"))
        .unwrap()
        .task;
    store
        .claim_task_at("ops", &ops_task.id, "worker", "lock-ops", Some(500), 100)
        .unwrap();
    let default_task = store
        .create_task("default", &operator, task("default ready"))
        .unwrap()
        .task;
    let runner = FakeRunner::new(7100);
    let capped = DispatchSettings {
        max_in_progress: Some(1),
        memory_guard: false,
        ..DispatchSettings::default()
    };
    let report = dispatch_tick_with_probe(&store, &runner, &capped, 1000, &ProbeAllAlive)
        .await
        .unwrap();
    assert!(
        report.spawned.is_empty(),
        "ops running counts against host cap"
    );
    let allowed = DispatchSettings {
        max_in_progress: Some(2),
        ..capped.clone()
    };
    let report = dispatch_tick_with_probe(&store, &runner, &allowed, 1001, &ProbeAllAlive)
        .await
        .unwrap();
    assert_eq!(report.spawned[0].0, default_task.id);

    // Memory pressure guard: critical defers all spawns, elevated caps at one.
    let (_dir_mem, mem_store) = open_store();
    mem_store
        .create_task("default", &operator, task("one"))
        .unwrap();
    mem_store
        .create_task("default", &operator, task("two"))
        .unwrap();
    let gib = 1024 * 1024;
    let critical = DispatchSettings {
        memory_guard: true,
        memory_sample: Some(MemorySample {
            mem_total_kib: Some(8 * gib),
            mem_available_kib: Some(10 * 1024),
        }),
        ..DispatchSettings::default()
    };
    let mem_runner = FakeRunner::new(7200);
    let report = dispatch_tick_with_probe(&mem_store, &mem_runner, &critical, 2000, &ProbeAllAlive)
        .await
        .unwrap();
    assert_eq!(report.memory_pressure.as_deref(), Some("critical"));
    assert!(report.spawned.is_empty());

    let elevated = DispatchSettings {
        memory_sample: Some(MemorySample {
            mem_total_kib: Some(gib),
            mem_available_kib: Some(100 * 1024),
        }),
        ..critical.clone()
    };
    let report = dispatch_tick_with_probe(&mem_store, &mem_runner, &elevated, 2001, &ProbeAllAlive)
        .await
        .unwrap();
    assert_eq!(report.memory_pressure.as_deref(), Some("elevated"));
    assert_eq!(
        report.spawned.len(),
        1,
        "elevated limits to one spawn per tick"
    );

    // Profile allowlist preflight claims nothing unless the assignee is listed.
    let (_dir_allow, allow_store) = open_store();
    allow_store
        .create_task("default", &operator, task("blocked by allowlist"))
        .unwrap();
    let allow_runner = FakeRunner::new(7300);
    let denied = DispatchSettings {
        dispatch_profiles: Some(vec!["someone_else".to_owned()]),
        ..DispatchSettings::default()
    };
    let report =
        dispatch_tick_with_probe(&allow_store, &allow_runner, &denied, 3000, &ProbeAllAlive)
            .await
            .unwrap();
    assert_eq!(report.skipped_profile_not_allowed.len(), 1);
    assert!(report.spawned.is_empty());
    assert!(allow_runner.calls().is_empty());
    let empty_allow = DispatchSettings {
        dispatch_profiles: Some(Vec::new()),
        ..DispatchSettings::default()
    };
    let report = dispatch_tick_with_probe(
        &allow_store,
        &allow_runner,
        &empty_allow,
        3001,
        &ProbeAllAlive,
    )
    .await
    .unwrap();
    assert_eq!(report.skipped_profile_not_allowed.len(), 1);
    assert!(report.spawned.is_empty());

    // Review lane force-loads the sdlc-review skill into the worker handoff.
    let (_dir_review, review_store) = open_store();
    let review_task = review_store
        .create_task("default", &operator, task("needs review"))
        .unwrap()
        .task;
    let run = review_store
        .claim_task_at("default", &review_task.id, "worker", "lock-r", Some(60), 1)
        .unwrap();
    let worker = KanbanActor::worker("worker", &review_task.id, Some(run.id), None);
    review_store
        .request_review(
            "default",
            &worker,
            &review_task.id,
            hermes_sqlite::ReviewInput {
                summary: "ready".to_owned(),
                metadata: None,
                reviewer: Some("worker".to_owned()),
            },
            Some(run.id),
        )
        .unwrap();
    let review_runner = FakeRunner::new(7400);
    let report = dispatch_tick_with_probe(
        &review_store,
        &review_runner,
        &DispatchSettings::default(),
        4000,
        &ProbeAllAlive,
    )
    .await
    .unwrap();
    assert_eq!(report.spawned.len(), 1, "{report:?}");
    let calls = review_runner.calls();
    assert!(
        calls[0]
            .task
            .skills
            .iter()
            .any(|skill| skill == "sdlc-review"),
        "{:?}",
        calls[0].task.skills
    );
    assert!(
        calls[0].prompt.contains("Force-load skills: sdlc-review"),
        "{}",
        calls[0].prompt
    );
    assert_eq!(calls[0].env["HERMES_KANBAN_SKILLS"], "sdlc-review");
}
