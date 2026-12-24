#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hermes_runtime::automation::{AutomationDriver, IdleWakeKind, poll_idle};
use hermes_runtime::clock::{Clock, FakeClock};
use hermes_runtime::goal::{
    FnAsyncGoalJudge, FnGoalJudge, GoalJudgeRequest, GoalManager, GoalProbes, JudgeError,
};
use hermes_runtime::heartbeat::{
    HeartbeatManager, HeartbeatState, dispatch_heartbeat_command, format_interval as hb_format,
    save_heartbeat,
};
use hermes_runtime::loops::{
    DEFAULT_MAX_TICKS, LOOP_COMPLETE_MARKER, LOOP_HELP, LoopConfig, LoopManager, LoopState,
    clear_loop, digest_response, dispatch_loop_command, format_interval, heartbeat_control_output,
    list_active_loops, load_loop, migrate_loop_to_session, parse_interval_token, parse_loop_args,
    response_signals_complete, store_has_active_loop,
};
use hermes_runtime::state_meta::{MemoryStateMeta, StateMetaStore};

fn store() -> Arc<MemoryStateMeta> {
    Arc::new(MemoryStateMeta::new())
}

fn fake_clock(now: f64) -> Arc<FakeClock> {
    Arc::new(FakeClock::new(now))
}

fn manager(session: &str, store: Arc<MemoryStateMeta>, clock: Arc<FakeClock>) -> LoopManager {
    LoopManager::new(
        session,
        store as Arc<dyn StateMetaStore>,
        clock as Arc<dyn Clock>,
    )
}

#[test]
fn interval_tokens_and_loop_argument_parsing_match_upstream() {
    for (token, expected) in [
        ("30s", Some(30)),
        ("5m", Some(300)),
        ("2h", Some(7200)),
        ("1h30m", Some(5400)),
        ("30M", Some(1800)),
        ("1.5h", Some(5400)),
        ("90min", Some(5400)),
        ("1d", Some(86400)),
    ] {
        assert_eq!(parse_interval_token(token), expected, "{token}");
    }
    for token in ["", "3", "check", "5x", "0m", "0s"] {
        assert_eq!(parse_interval_token(token), None, "{token}");
    }

    let fixed = parse_loop_args("5m check the deploy status");
    assert_eq!(fixed.interval_seconds, Some(300));
    assert_eq!(fixed.prompt, "check the deploy status");
    assert!(fixed.error.is_none());

    let every = parse_loop_args("every 10m /recap");
    assert_eq!(every.interval_seconds, Some(600));
    assert_eq!(every.prompt, "/recap");

    let self_paced = parse_loop_args("keep refining the failing test until the suite passes");
    assert_eq!(self_paced.interval_seconds, None);
    assert!(self_paced.prompt.starts_with("keep refining"));

    let flags = parse_loop_args("2m poll --times 5 --until it is green");
    assert_eq!(flags.interval_seconds, Some(120));
    assert_eq!(flags.prompt, "poll");
    assert_eq!(flags.times, 5);
    assert_eq!(flags.until, "it is green");

    let standalone = parse_loop_args("10m check CI --later --forever");
    assert!(standalone.later && standalone.forever);
    assert_eq!(standalone.prompt, "check CI");

    let from_heartbeat = parse_loop_args("90sec check CI");
    assert_eq!(from_heartbeat.interval_seconds, Some(90));

    let leading_number = parse_loop_args("3 things to verify in the repo");
    assert_eq!(leading_number.interval_seconds, None);
    assert!(leading_number.prompt.starts_with("3 things"));

    assert_eq!(parse_loop_args("").error.as_deref(), Some("empty"));
    assert!(
        parse_loop_args("5m")
            .error
            .unwrap()
            .contains("missing prompt")
    );
    assert!(
        parse_loop_args("2m poll --times zero")
            .error
            .unwrap()
            .contains("--times")
    );
}

#[test]
fn interval_formatting_marker_and_digest() {
    assert_eq!(format_interval(30.0), "30s");
    assert_eq!(format_interval(300.0), "5m");
    assert_eq!(format_interval(5400.0), "1h30m");
    assert_eq!(format_interval(90.0), "1m30s");
    assert_eq!(format_interval(0.0), "0s");

    assert!(response_signals_complete("Deploy is live.\nLOOP_COMPLETE"));
    assert!(response_signals_complete("done\nLOOP_COMPLETE."));
    assert!(!response_signals_complete(
        "I will emit LOOP_COMPLETE when finished"
    ));
    assert!(!response_signals_complete(""));
    assert_eq!(LOOP_COMPLETE_MARKER, "LOOP_COMPLETE");

    assert_eq!(
        digest_response("Still building. Checked at 14:02:33"),
        digest_response("Still building. Checked at 14:07:33")
    );
    assert_ne!(
        digest_response("queue depth is 5"),
        digest_response("queue depth is 2 — draining")
    );
}

#[test]
fn loop_state_roundtrip_old_rows_and_persistence() {
    let state = LoopState {
        prompt: "check CI".to_owned(),
        mode: "interval".to_owned(),
        interval_seconds: 300.0,
        current_delay: 300.0,
        times: 5,
        until: "ci is green".to_owned(),
        ticks_fired: 2,
        route: BTreeMap::from([("platform".to_owned(), "telegram".to_owned())]),
        ..LoopState::default()
    };
    let loaded = LoopState::from_json(&state.to_json()).unwrap();
    assert_eq!(loaded.prompt, "check CI");
    assert_eq!(loaded.interval_seconds, 300.0);
    assert_eq!(loaded.times, 5);
    assert_eq!(loaded.route["platform"], "telegram");
    let old = LoopState::from_json(r#"{"prompt": "p"}"#).unwrap();
    assert_eq!(old.prompt, "p");
    assert_eq!(old.status, "active");
    assert!(old.route.is_empty());

    let store = store();
    let clock = fake_clock(100.0);
    let mut mgr = manager("sess-1", store.clone(), clock.clone());
    mgr.set("check the deploy", Some(300), 0, "", None, false, false)
        .unwrap();
    let loaded = load_loop(&*store, "sess-1").unwrap();
    assert_eq!(loaded.prompt, "check the deploy");
    assert_eq!(loaded.status, "active");
    assert!(mgr.clear());
    assert_eq!(load_loop(&*store, "sess-1").unwrap().status, "cleared");
    assert!(!mgr.clear());

    let clock = fake_clock(100.0);
    manager("a", store.clone(), clock.clone())
        .set("task a", Some(60), 0, "", None, false, false)
        .unwrap();
    let mut b = manager("b", store.clone(), clock.clone());
    b.set("task b", Some(60), 0, "", None, false, false)
        .unwrap();
    b.pause("user-paused");
    let active: Vec<String> = list_active_loops(&*store)
        .into_iter()
        .map(|(sid, _)| sid)
        .collect();
    assert_eq!(active, ["a"]);
    assert!(store_has_active_loop(&*store).unwrap());
    store.set("loop:corrupt", "not json").unwrap();
    assert!(store_has_active_loop(&*store).unwrap());
    let empty = MemoryStateMeta::new();
    assert!(!store_has_active_loop(&empty).unwrap());

    assert!(migrate_loop_to_session(&*store, "a", "child"));
    assert_eq!(load_loop(&*store, "child").unwrap().prompt, "task a");
    assert_eq!(load_loop(&*store, "a").unwrap().status, "cleared");
    assert!(!migrate_loop_to_session(&*store, "a", "child"));
    assert!(!migrate_loop_to_session(&*store, "same", "same"));
    clear_loop(&*store, "none");
}

#[test]
fn loop_controls_and_tick_lifecycle_use_claims_and_caps() {
    let store = store();
    let clock = fake_clock(1000.0);
    let mut mgr = manager("t1", store.clone(), clock.clone());
    let state = mgr
        .set("poll", Some(300), 0, "", None, false, false)
        .unwrap();
    assert!(mgr.is_due(None));
    assert_eq!(state.mode, "interval");
    let wakeup = mgr.fire_tick().unwrap();
    assert!(wakeup.contains("[/loop wakeup #1"));
    assert!(wakeup.contains("poll"));
    assert!(wakeup.contains("LOOP_COMPLETE"));
    assert!(mgr.state().unwrap().awaiting_response);
    assert!(!mgr.is_due(None));
    assert!(mgr.fire_tick().is_none());
    let claim = mgr.state().unwrap().queued_turn.clone();
    assert!(mgr.owns_tick(&claim));
    assert!(mgr.abandon_tick());
    assert!(!mgr.state().unwrap().awaiting_response);
    assert_eq!(mgr.state().unwrap().ticks_fired, 0);

    // Slash-prompt loops return the raw command.
    mgr.set("/recap", Some(300), 0, "", None, false, false)
        .unwrap();
    assert_eq!(mgr.fire_tick().as_deref(), Some("/recap"));

    let noop = FnGoalJudge(|_: &GoalJudgeRequest<'_>| Ok("{}".to_owned()));
    // Marker stop.
    let mut mgr = manager("t2", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let decision = mgr.complete_tick("The deploy is live.\nLOOP_COMPLETE", &noop);
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("done"));
    assert!(decision.message.contains("task complete"));

    // Times cap.
    let mut mgr = manager("t3", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 1, "", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let decision = mgr.complete_tick("still building", &noop);
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("done"));
    assert!(decision.message.contains("1/1"));

    // Max ticks backstop pauses.
    let max_one = LoopConfig {
        max_ticks: 1,
        ..LoopConfig::default()
    };
    let mut mgr = LoopManager::with_config(
        "t4",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        max_one,
    );
    mgr.set("poll", Some(300), 0, "", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let decision = mgr.complete_tick("still building", &noop);
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("paused"));

    // Continue reschedules from turn end.
    let mut mgr = manager("t5", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    clock.advance(10.0);
    let decision = mgr.complete_tick("still building", &noop);
    assert!(!decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("active"));
    assert!(!mgr.state().unwrap().awaiting_response);
    assert_eq!(mgr.state().unwrap().next_due_at, 1310.0);

    // Pause mid-tick clears awaiting and resume re-arms soon.
    clock.advance(300.0);
    assert!(mgr.fire_tick().is_some());
    mgr.pause("user-paused");
    assert!(!mgr.state().unwrap().awaiting_response);
    mgr.resume();
    assert!(mgr.is_active());
    assert_eq!(mgr.state().unwrap().next_due_at, 1315.0);

    // Minimum interval is clamped.
    let mut mgr = manager("t6", store.clone(), clock.clone());
    let state = mgr.set("poll", Some(1), 0, "", None, false, false).unwrap();
    assert_eq!(state.interval_seconds, 30.0);

    // Forever drops the default cap; later holds the first run.
    let t7_clock = fake_clock(1000.0);
    let mut mgr = manager("t7", store.clone(), t7_clock);
    let out = dispatch_loop_command(&mut mgr, "10m check CI --later --forever", None, None);
    assert!(out.created);
    assert!(out.output.contains("First wakeup in 10m"));
    assert_eq!(mgr.state().unwrap().max_ticks, 0);
    assert!(mgr.state().unwrap().quiet);
    assert!(!mgr.is_due(Some(1590.0)));
    assert!(mgr.is_due(Some(1601.0)));

    // Default cap is unchanged without --forever.
    let mut mgr = manager("t8", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "", None, false, false)
        .unwrap();
    assert_eq!(mgr.state().unwrap().max_ticks, DEFAULT_MAX_TICKS);
    assert_eq!(hb_format(600), "10m");
}

#[test]
fn until_judge_sync_and_async_handle_done_blocked_and_errors() {
    let store = store();
    let clock = fake_clock(1000.0);
    let mut mgr = manager("u1", store.clone(), clock.clone());
    mgr.set(
        "poll",
        Some(300),
        0,
        "the suite is green",
        None,
        false,
        false,
    )
    .unwrap();
    mgr.fire_tick().unwrap();
    let done = FnGoalJudge(|_: &GoalJudgeRequest<'_>| {
        Ok(r#"{"verdict":"done","reason":"suite green"}"#.to_owned())
    });
    let decision = mgr.complete_tick("All 500 tests passed.", &done);
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("done"));
    assert!(decision.message.contains("suite green"));

    let mut mgr = manager("u2", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "ci green", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let blocked = FnGoalJudge(|_: &GoalJudgeRequest<'_>| {
        Ok(r#"{"verdict":"blocked","reason":"repo deleted"}"#.to_owned())
    });
    let decision = mgr.complete_tick("no repo", &blocked);
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("paused"));
    assert!(decision.message.contains("unachievable"));

    let mut mgr = manager("u3", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "green", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let failing = FnGoalJudge(|_: &GoalJudgeRequest<'_>| Err(JudgeError::transport("down")));
    let decision = mgr.complete_tick("some output", &failing);
    assert!(!decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("active"));

    // Async judge path (production host seam).
    let mut mgr = manager("u4", store.clone(), clock.clone());
    mgr.set("poll", Some(300), 0, "green", None, false, false)
        .unwrap();
    mgr.fire_tick().unwrap();
    let judge = FnAsyncGoalJudge(|_, prompt: String| async move {
        assert!(prompt.contains("green"));
        assert!(prompt.contains("green output"));
        Ok::<String, JudgeError>(r#"{"verdict":"done","reason":"all green"}"#.to_owned())
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let decision = runtime.block_on(mgr.complete_tick_async("green output", &judge));
    assert!(decision.stopped);
    assert_eq!(decision.status.as_deref(), Some("done"));
}

#[test]
fn self_paced_loop_backs_off_on_unchanged_output_and_resets_on_change() {
    let store = store();
    let clock = fake_clock(1000.0);
    let mut mgr = manager("sp", store.clone(), clock.clone());
    let state = mgr
        .set("watch the queue", None, 0, "", None, false, false)
        .unwrap();
    assert_eq!(state.mode, "self_paced");
    let floor = state.current_delay;
    assert_eq!(floor, 60.0);
    let noop = FnGoalJudge(|_: &GoalJudgeRequest<'_>| Ok("{}".to_owned()));
    mgr.fire_tick().unwrap();
    mgr.complete_tick("queue depth is 5", &noop);
    assert_eq!(mgr.state().unwrap().current_delay, floor);
    clock.advance(1000.0);
    mgr.fire_tick().unwrap();
    mgr.complete_tick("queue depth is 5", &noop);
    assert_eq!(mgr.state().unwrap().current_delay, floor * 2.0);
    clock.advance(1000.0);
    mgr.fire_tick().unwrap();
    mgr.complete_tick("queue depth is 2 — draining", &noop);
    assert_eq!(mgr.state().unwrap().current_delay, floor);
}

#[test]
fn dispatch_loop_command_create_controls_heartbeat_form_and_errors() {
    let store = store();
    let clock = fake_clock(1000.0);
    let mut mgr = manager("d1", store.clone(), clock.clone());

    let empty = dispatch_loop_command(&mut mgr, "", None, None);
    assert!(!empty.created);
    assert!(empty.output.contains("No loop set"));
    assert_eq!(
        dispatch_loop_command(&mut mgr, "help", None, None).output,
        LOOP_HELP
    );

    let created = dispatch_loop_command(&mut mgr, "1h check the deploy", None, None);
    assert!(created.created);
    assert!(created.output.contains("Loop set (every 1h)"));
    assert!(created.output.contains("fires now"));

    let raised = dispatch_loop_command(&mut mgr, "5s short poll", None, None);
    assert!(raised.created);
    assert!(raised.output.contains("interval raised to the 30s minimum"));
    assert!(raised.output.contains("replaced the previous loop"));

    let self_paced = dispatch_loop_command(&mut mgr, "keep fixing the tests", None, None);
    assert!(self_paced.output.contains("Self-paced"));
    assert!(self_paced.output.contains("backs off up to 15m"));
    assert_eq!(
        dispatch_loop_command(&mut mgr, "5m poll --times banana", None, None).output,
        "/loop: --times expects a positive integer, got 'banana'"
    );

    let paused = dispatch_loop_command(&mut mgr, "pause", None, None);
    assert!(paused.output.contains("paused"));
    assert!(!paused.created);
    let resumed = dispatch_loop_command(&mut mgr, "resume", None, None);
    assert!(resumed.output.contains("resumed"));
    let stopped = dispatch_loop_command(&mut mgr, "stop", None, None);
    assert_eq!(stopped.output, "✓ Loop stopped.");
    assert_eq!(
        dispatch_loop_command(&mut mgr, "stop", None, None).output,
        "No active loop."
    );

    // Stored route is preserved on a new loop.
    let route = BTreeMap::from([
        ("platform".to_owned(), "telegram".to_owned()),
        ("chat_id".to_owned(), "42".to_owned()),
    ]);
    dispatch_loop_command(&mut mgr, "5m ping", Some(&route), None);
    assert_eq!(load_loop(&*store, "d1").unwrap().route, route);

    // A saved heartbeat row keeps its own driver and /loop controls reach it.
    let hb_clock = fake_clock(1000.0);
    save_heartbeat(
        &*store,
        "hb",
        &HeartbeatState {
            prompt: "ping the queue".to_owned(),
            interval_seconds: 120,
            created_at: 700.0,
            ..HeartbeatState::default()
        },
    );
    let mut hb = HeartbeatManager::new(
        "hb",
        store.clone() as Arc<dyn StateMetaStore>,
        hb_clock.clone() as Arc<dyn Clock>,
    );
    let mut mgr = manager("hb", store.clone(), hb_clock.clone());
    let status = dispatch_loop_command(&mut mgr, "status", None, Some(&mut hb));
    assert!(status.output.contains("↻ Loop (active, every 2m, no limit"));
    assert!(hb.due_prompt(None).is_some());
    let pause = dispatch_loop_command(&mut mgr, "pause", None, Some(&mut hb));
    assert_eq!(pause.heartbeat.as_deref(), Some("pause"));
    assert_eq!(
        hermes_runtime::heartbeat::load_heartbeat(&*store, "hb")
            .unwrap()
            .status,
        "paused"
    );
    let resume = dispatch_loop_command(&mut mgr, "resume", None, Some(&mut hb));
    assert_eq!(resume.heartbeat.as_deref(), Some("resume"));
    dispatch_loop_command(&mut mgr, "5m watch the deploy", None, Some(&mut hb));
    assert!(mgr.has_loop());
    let status = dispatch_loop_command(&mut mgr, "status", None, Some(&mut hb));
    assert!(status.output.contains("Loop (active"));
    assert!(status.output.contains("every 2m, no limit"));
    // /loop stop still ends the loop while the heartbeat row remains.
    assert_eq!(
        dispatch_loop_command(&mut mgr, "stop", None, Some(&mut hb)).output,
        "✓ Loop stopped."
    );
    assert!(load_loop(&*store, "hb").unwrap().status == "cleared");
    // The cleared loop row must not swallow heartbeat controls.
    let pause = dispatch_loop_command(&mut mgr, "pause", None, Some(&mut hb));
    assert_eq!(pause.heartbeat.as_deref(), Some("pause"));
    let stop = dispatch_loop_command(&mut mgr, "stop", None, Some(&mut hb));
    assert_eq!(stop.heartbeat.as_deref(), Some("stop"));
    assert_eq!(stop.output, "✓ Loop stopped.");
    let mut extra_hb = HeartbeatManager::new(
        "hb",
        store.clone() as Arc<dyn StateMetaStore>,
        hb_clock as Arc<dyn Clock>,
    );
    assert_eq!(
        heartbeat_control_output(&mut extra_hb, "pause"),
        "No loop set."
    );
}

#[test]
fn heartbeat_slash_command_surface_sets_controls_and_reports_errors() {
    let store = store();
    let clock = fake_clock(100.0);
    let mut mgr = HeartbeatManager::new(
        "hb-slash",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
    );
    assert!(dispatch_heartbeat_command(&mut mgr, "").contains("No heartbeat"));
    let set = dispatch_heartbeat_command(&mut mgr, "every 10m check the deploy");
    assert!(set.contains("Heartbeat set (every 10m): check the deploy"));
    assert!(dispatch_heartbeat_command(&mut mgr, "status").contains("Heartbeat (every 10m"));
    assert!(dispatch_heartbeat_command(&mut mgr, "pause").contains("paused"));
    assert!(!mgr.is_active());
    assert!(dispatch_heartbeat_command(&mut mgr, "resume").contains("resumed"));
    assert!(mgr.is_active());
    assert!(dispatch_heartbeat_command(&mut mgr, "stop").contains("stopped"));
    assert!(!mgr.has_heartbeat());
    assert!(dispatch_heartbeat_command(&mut mgr, "5s too fast").contains("at least 60s"));
    assert!(dispatch_heartbeat_command(&mut mgr, "banana prompt").contains("not an interval"));
    assert!(dispatch_heartbeat_command(&mut mgr, "every 10m").contains("Usage: /heartbeat"));
    assert_eq!(
        dispatch_heartbeat_command(&mut mgr, "help"),
        hermes_runtime::heartbeat::HEARTBEAT_HELP
    );
}

struct ToggleProbes {
    alive: Mutex<HashSet<u32>>,
    sessions: Mutex<HashSet<String>>,
    delegations: AtomicUsize,
}

impl ToggleProbes {
    fn new() -> Self {
        Self {
            alive: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashSet::new()),
            delegations: AtomicUsize::new(0),
        }
    }
}

impl GoalProbes for ToggleProbes {
    fn pid_alive(&self, pid: u32) -> bool {
        self.alive.lock().unwrap().contains(&pid)
    }

    fn session_waiting(&self, session_id: &str) -> bool {
        self.sessions.lock().unwrap().contains(session_id)
    }

    fn active_delegations(&self, _session_id: &str) -> usize {
        self.delegations.load(Ordering::Relaxed)
    }
}

fn driver(
    session: &str,
    store: Arc<MemoryStateMeta>,
    clock: Arc<FakeClock>,
    probes: Arc<ToggleProbes>,
) -> AutomationDriver {
    AutomationDriver::new(
        session,
        store as Arc<dyn StateMetaStore>,
        clock as Arc<dyn Clock>,
        probes as Arc<dyn GoalProbes>,
        LoopConfig::default(),
    )
}

#[test]
fn idle_driver_prioritizes_goal_barrier_loop_and_heartbeat_with_deferrals() {
    let store = store();
    let clock = fake_clock(1000.0);
    let probes = Arc::new(ToggleProbes::new());
    probes.alive.lock().unwrap().insert(4242);

    // Active unparked goal blocks both /loop and heartbeat wakeups.
    let mut goal = GoalManager::new(
        "idle",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone() as Arc<dyn GoalProbes>,
    );
    goal.set("finish the migration", Some(5), None).unwrap();
    manager("idle", store.clone(), clock.clone())
        .set("check CI", Some(60), 0, "", None, false, false)
        .unwrap();
    let mut hb = HeartbeatManager::new(
        "idle",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
    );
    hb.set("ping", 60).unwrap();
    clock.advance(120.0);
    let mut drv = driver("idle", store.clone(), clock.clone(), probes.clone());
    assert!(drv.poll_idle().is_none());
    // Heartbeat remains due (deferred, not consumed).
    assert!(
        HeartbeatManager::new(
            "idle",
            store.clone() as Arc<dyn StateMetaStore>,
            clock.clone() as Arc<dyn Clock>,
        )
        .state()
        .unwrap()
        .is_due(clock.now())
    );

    // Reset heartbeat fire and park the goal on a live pid: loop fires.
    let mut goal = GoalManager::new(
        "idle",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone() as Arc<dyn GoalProbes>,
    );
    goal.wait_on(4242, "CI").unwrap();
    let wake = drv.poll_idle().expect("loop fires while goal is parked");
    assert_eq!(wake.kind, IdleWakeKind::Loop);
    assert!(wake.prompt.contains("check CI"));
    assert_eq!(wake.count, Some(1));
    // Loop tick is claimed: a second poll does not double-fire and now heartbeat fires.
    let wake = drv
        .poll_idle()
        .expect("heartbeat fires once loop is awaiting");
    assert_eq!(wake.kind, IdleWakeKind::Heartbeat);
    assert!(wake.prompt.contains("ping"));
    assert_eq!(wake.count, Some(1));
    assert!(drv.poll_idle().is_none());

    // Barrier lifts when pid exits -> GoalBarrierLifted prompt wins next.
    probes.alive.lock().unwrap().remove(&4242);
    let wake = drv.poll_idle().expect("barrier lift resumes goal");
    assert_eq!(wake.kind, IdleWakeKind::GoalBarrierLifted);
    assert!(wake.prompt.contains("Continuing toward your standing goal"));
    assert!(wake.prompt.contains("finish the migration"));

    // Timed barrier lifts with the fake clock.
    let clock = fake_clock(500.0);
    let probes = Arc::new(ToggleProbes::new());
    let mut goal = GoalManager::new(
        "timed",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone() as Arc<dyn GoalProbes>,
    );
    goal.set("timed goal", Some(5), None).unwrap();
    goal.wait_for_seconds(120, "backoff", 0).unwrap();
    let mut drv = driver("timed", store.clone(), clock.clone(), probes.clone());
    assert!(drv.poll_idle().is_none());
    clock.advance(121.0);
    let wake = drv.poll_idle().unwrap();
    assert_eq!(wake.kind, IdleWakeKind::GoalBarrierLifted);
    assert!(wake.prompt.contains("timed goal"));

    // Convenience helpers agree.
    let goal_blocks = hermes_runtime::automation::goal_blocks_idle_wakeup(
        "idle",
        store.clone() as Arc<dyn StateMetaStore>,
        clock.clone() as Arc<dyn Clock>,
        probes.clone() as Arc<dyn GoalProbes>,
    );
    assert!(goal_blocks);
    let wake = poll_idle(
        "none",
        store.clone() as Arc<dyn StateMetaStore>,
        clock as Arc<dyn Clock>,
        probes as Arc<dyn GoalProbes>,
        LoopConfig::default(),
    );
    assert!(wake.is_none());
}

#[test]
fn snapshot_helpers_keep_clock_driven_due_and_roundtrip_states() {
    let store = store();
    let clock = fake_clock(100.0);
    let mut mgr = manager("snap", store.clone(), clock.clone());
    mgr.set("poll", Some(60), 0, "", None, false, false)
        .unwrap();
    clock.advance(70.0);
    let state = mgr.state().unwrap();
    assert_eq!(state.remaining_label(clock.now()), "due now");
    assert!(mgr.is_due(None));
    let serialized = state.to_json();
    assert_eq!(LoopState::from_json(&serialized).unwrap(), *state);
}
