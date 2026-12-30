#![forbid(unsafe_code)]

use std::sync::Arc;

use hermes_runtime::clock::{Clock, FakeClock};
use hermes_runtime::goal::{
    FakeProbes, FnGateRunner, FnGoalJudge, GateResult, GoalJudgeRequest, GoalManager, load_goal,
};
use hermes_runtime::heartbeat::{HeartbeatManager, load_heartbeat};
use hermes_runtime::state_meta::StateMetaStore;
use hermes_sqlite::{SqliteStateMeta, state_meta_get, state_meta_list_prefix, state_meta_set};

#[tokio::test]
async fn sqlite_state_meta_persists_goals_and_heartbeats_with_existing_key_shape() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    let store = Arc::new(SqliteStateMeta::new(&root));
    let clock = Arc::new(FakeClock::new(1000.0));
    let probes = Arc::new(FakeProbes::new());
    let mut goal = GoalManager::new(
        "persisted-session",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone(),
    );
    goal.set("ship the feature", Some(7), None).unwrap();
    goal.add_subgoal("write tests").unwrap();
    goal.add_gate("echo ok", Some(9), Some(2)).unwrap();
    goal.wait_for_seconds(30, "backoff", 0).unwrap();

    let reloaded = GoalManager::new(
        "persisted-session",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone(),
    );
    let state = reloaded.state().expect("persisted goal loads");
    assert_eq!(state.goal, "ship the feature");
    assert_eq!(state.max_turns, 7);
    assert_eq!(state.subgoals, ["write tests"]);
    assert_eq!(state.gates[0].command, "echo ok");
    assert_eq!(state.gates[0].timeout_seconds, 9);
    assert_eq!(state.gates[0].max_retries, 2);
    assert!(state.waiting_until > 0.0);

    // Existing point-read/async write helpers read and write the same row.
    let raw = state_meta_get(&root, "goal:persisted-session")
        .unwrap()
        .expect("raw state_meta row");
    assert!(raw.contains("\"goal\":\"ship the feature\""));
    state_meta_set(
        root.clone(),
        "goal:manual".to_owned(),
        r#"{"goal":"manual goal","status":"active"}"#.to_owned(),
    )
    .await
    .unwrap();
    let manual = load_goal(&*store, "manual").unwrap();
    assert_eq!(manual.goal, "manual goal");
    assert_eq!(manual.max_turns, 20);
    let rows = state_meta_list_prefix(&root, "goal:").unwrap();
    let keys: Vec<&str> = rows.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["goal:manual", "goal:persisted-session"]);

    // Goal evaluation (after the timed barrier elapses) persists through the same store.
    clock.advance(31.0);
    let judge = FnGoalJudge(|_: &GoalJudgeRequest<'_>| {
        Ok(r#"{"verdict":"done","reason":"verified"}"#.to_owned())
    });
    let gates = FnGateRunner(|_: &str, _: u64| GateResult {
        passed: true,
        exit_code: 0,
        output_tail: String::new(),
    });
    let mut goal = GoalManager::new(
        "persisted-session",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone(),
    );
    let decision = goal.evaluate_after_turn(&judge, &gates, "finished", &[], 0);
    assert_eq!(decision.status.as_deref(), Some("done"));
    let stored = SqliteStateMeta::new(&root)
        .get("goal:persisted-session")
        .unwrap()
        .unwrap();
    assert!(stored.contains("\"status\":\"done\""));

    // Heartbeat rows share state_meta under `heartbeat:<sid>`.
    let mut heartbeat = HeartbeatManager::new(
        "persisted-session",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
    );
    heartbeat.set("watch CI", 600).unwrap();
    assert_eq!(
        load_heartbeat(&SqliteStateMeta::new(&root), "persisted-session")
            .unwrap()
            .prompt,
        "watch CI"
    );
    assert!(
        state_meta_list_prefix(&root, "heartbeat:")
            .unwrap()
            .iter()
            .any(|(key, _)| key == "heartbeat:persisted-session")
    );
    let missing = tempfile::tempdir().unwrap();
    assert!(
        state_meta_list_prefix(&missing.path().join("absent"), "goal:")
            .unwrap()
            .is_empty()
    );
    assert!(
        state_meta_get(&missing.path().join("absent"), "goal:x")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn sqlite_state_meta_replace_is_an_atomic_compare_and_set() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    let store = SqliteStateMeta::new(&root);
    assert!(store.replace("cas:key", None, "v1").unwrap());
    assert!(!store.replace("cas:key", None, "stale-absent").unwrap());
    assert_eq!(store.get("cas:key").unwrap().as_deref(), Some("v1"));
    assert!(!store.replace("cas:key", Some("other"), "v2").unwrap());
    assert_eq!(store.get("cas:key").unwrap().as_deref(), Some("v1"));
    assert!(store.replace("cas:key", Some("v1"), "v2").unwrap());
    assert_eq!(store.get("cas:key").unwrap().as_deref(), Some("v2"));
    assert_eq!(
        hermes_sqlite::state_meta_get_sync(&root, "cas:key")
            .unwrap()
            .as_deref(),
        Some("v2")
    );
    // Two managers over the same loop row: only the one holding the current snapshot claims.
    let clock = Arc::new(FakeClock::new(1000.0));
    let make = || {
        hermes_runtime::loops::LoopManager::new(
            "cas-loop",
            Arc::new(SqliteStateMeta::new(&root)) as Arc<dyn StateMetaStore>,
            clock.clone() as Arc<dyn Clock>,
        )
    };
    let mut first = make();
    first
        .set("watch CI", Some(60), 0, "", None, false, false)
        .unwrap();
    let mut stale = make();
    assert!(first.fire_tick().is_some());
    assert!(stale.fire_tick().is_none());
    assert!(stale.state().unwrap().awaiting_response);
    // Heartbeat claims share the same compare-and-set: only one manager records the fire.
    let heartbeat_store = Arc::new(SqliteStateMeta::new(&root)) as Arc<dyn StateMetaStore>;
    let mut first_hb = HeartbeatManager::new(
        "cas-hb",
        Arc::clone(&heartbeat_store),
        clock.clone() as Arc<dyn Clock>,
    );
    first_hb.set("tick", 600).unwrap();
    let mut stale_hb = HeartbeatManager::new(
        "cas-hb",
        Arc::clone(&heartbeat_store),
        clock.clone() as Arc<dyn Clock>,
    );
    clock.advance(601.0);
    assert!(first_hb.due_prompt(None).is_some());
    assert!(stale_hb.due_prompt(None).is_none());
    assert_eq!(
        load_heartbeat(&*heartbeat_store, "cas-hb")
            .unwrap()
            .fire_count,
        1
    );
}
