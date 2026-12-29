#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall, TurnEvent};
use hermes_runtime::clock::{Clock, FakeClock};
use hermes_runtime::goal::{
    BackgroundProcess, CONTINUATION_PROMPT_TEMPLATE, CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE,
    CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE, DEFAULT_MAX_TURNS, DRAFT_CONTRACT_SYSTEM_PROMPT,
    FakeProbes, FnAsyncGoalJudge, FnGateRunner, FnGoalJudge, GOAL_ALREADY_SEEN_KICK, GateResult,
    GoalContract, GoalGate, GoalJudge, GoalJudgeRequest, GoalManager, GoalState, GoalVerdict,
    JudgeError, MAX_BARRIER_WAIT_S, WaitDirective, clear_goal, draft_contract_prompt,
    goal_kick_prompt, load_goal, meta_key, migrate_goal_to_session, parse_contract,
    parse_drafted_contract, parse_judge_response, run_gate, save_goal,
};
use hermes_runtime::state_meta::{MemoryStateMeta, StateMetaStore};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation, TurnInput, TurnLimits,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn fixture(
    session: &str,
    store: Arc<MemoryStateMeta>,
    clock: Arc<FakeClock>,
    probes: Arc<FakeProbes>,
) -> GoalManager {
    GoalManager::new(
        session,
        store as Arc<dyn StateMetaStore>,
        clock as Arc<dyn Clock>,
        probes,
    )
}

fn manager_with_goal(goal: &str, max_turns: Option<usize>) -> GoalManager {
    let mut manager = fixture(
        "goal-session",
        Arc::new(MemoryStateMeta::new()),
        Arc::new(FakeClock::new(1000.0)),
        Arc::new(FakeProbes::new()),
    );
    manager
        .set(goal, max_turns, None)
        .expect("set goal succeeds");
    manager
}

fn static_judge(
    raw: &'static str,
) -> FnGoalJudge<impl Fn(&GoalJudgeRequest<'_>) -> Result<String, JudgeError> + Send + Sync> {
    FnGoalJudge(move |_: &GoalJudgeRequest<'_>| Ok(raw.to_owned()))
}

fn passthrough_gates() -> FnGateRunner<impl Fn(&str, u64) -> GateResult + Send + Sync> {
    FnGateRunner(|_: &str, _: u64| GateResult {
        passed: true,
        exit_code: 0,
        output_tail: String::new(),
    })
}

#[test]
fn judge_response_parses_all_verdict_shapes_and_wait_targets() {
    let done = parse_judge_response(r#"{"verdict": "done", "reason": "achieved"}"#);
    assert_eq!(done.verdict, GoalVerdict::Done);
    assert_eq!(done.reason, "achieved");
    assert!(!done.parse_failed);

    let legacy = parse_judge_response(r#"{"done": true, "reason": "legacy"}"#);
    assert_eq!(legacy.verdict, GoalVerdict::Done);
    assert_eq!(legacy.reason, "legacy");
    let legacy_string = parse_judge_response(r#"{"done": "yes"}"#);
    assert_eq!(legacy_string.verdict, GoalVerdict::Done);

    let fenced =
        parse_judge_response("```json\n{\"verdict\":\"blocked\",\"reason\":\"no path\"}\n```");
    assert_eq!(fenced.verdict, GoalVerdict::Blocked);

    let wait_session = parse_judge_response(
        r#"{"verdict": "wait", "wait_on_session": "proc_123", "reason": "CI running"}"#,
    );
    assert_eq!(wait_session.verdict, GoalVerdict::Wait);
    assert_eq!(
        wait_session.wait_directive,
        Some(WaitDirective::Session("proc_123".to_owned()))
    );
    let wait_pid =
        parse_judge_response(r#"{"verdict": "wait", "wait_on_pid": 4242, "reason": "CI running"}"#);
    assert_eq!(wait_pid.wait_directive, Some(WaitDirective::Pid(4242)));
    let wait_seconds =
        parse_judge_response(r#"{"verdict": "wait", "wait_for_seconds": 30, "reason": "backoff"}"#);
    assert_eq!(
        wait_seconds.wait_directive,
        Some(WaitDirective::Seconds(30))
    );

    let no_target = parse_judge_response(r#"{"verdict": "wait", "reason": "hmm"}"#);
    assert_eq!(no_target.verdict, GoalVerdict::Continue);
    assert!(no_target.reason.contains("no target"));
    assert!(!no_target.parse_failed);

    let empty = parse_judge_response("");
    assert_eq!(empty.verdict, GoalVerdict::Continue);
    assert!(empty.parse_failed);
    let prose = parse_judge_response("not json at all");
    assert_eq!(prose.verdict, GoalVerdict::Continue);
    assert!(prose.parse_failed);
}

#[test]
fn contract_parsing_and_legacy_goal_state_load() {
    let (headline, contract) = parse_contract(
        "port goal command\nverify: cargo test passes\nconstraint: no unsafe\ndone when: all green\n",
    );
    assert_eq!(headline, "port goal command");
    assert_eq!(contract.verification, "cargo test passes");
    assert_eq!(contract.constraints, "no unsafe");
    assert_eq!(contract.outcome, "all green");
    assert!(
        contract
            .render_block()
            .contains("- Verification: cargo test passes")
    );

    let old = r#"{"goal":"legacy goal","status":"active","turns_used":2,"created_at":1.0,"last_turn_at":2.0}"#;
    let state = GoalState::from_json(old).unwrap();
    assert_eq!(state.goal, "legacy goal");
    assert_eq!(state.max_turns, DEFAULT_MAX_TURNS as u32);
    assert!(state.subgoals.is_empty());
    assert!(state.gates.is_empty());
    assert!(state.contract.is_empty());
    assert_eq!(GoalState::from_json("{}").unwrap().status, "active");
}

#[test]
fn manager_lifecycle_persists_and_migrates_across_sessions() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(500.0));
    let probes = Arc::new(FakeProbes::new());
    let mut manager = fixture("parent", store.clone(), clock.clone(), probes.clone());
    let state = manager.set("ship it", Some(5), None).unwrap();
    assert_eq!(state.max_turns, 5);
    assert_eq!(manager.add_subgoal("write tests").unwrap(), "write tests");
    let gate = manager.add_gate("echo ok", Some(42), Some(7)).unwrap();
    assert_eq!(gate.timeout_seconds, 42);
    assert_eq!(gate.max_retries, 7);
    assert_eq!(
        manager.status_line(),
        "⊙ Goal (active, 0/5 turns, 1 subgoal, 1 gate): ship it"
    );

    let mut reloaded = fixture("parent", store.clone(), clock.clone(), probes.clone());
    assert_eq!(reloaded.state().unwrap().goal, "ship it");
    assert_eq!(reloaded.state().unwrap().gates[0].command, "echo ok");
    reloaded.pause("user-paused").unwrap();
    assert_eq!(reloaded.state().unwrap().status, "paused");
    assert!(reloaded.resume(true).is_some());
    assert_eq!(reloaded.state().unwrap().turns_used, 0);
    assert_eq!(reloaded.remove_subgoal(1).unwrap(), "write tests");
    assert_eq!(reloaded.clear_gates().unwrap(), 1);
    assert_eq!(
        reloaded.remove_gate(1),
        Err("index out of range (1..0)".to_owned())
    );
    assert_eq!(
        reloaded.remove_subgoal(0),
        Err("index out of range (1..0)".to_owned())
    );

    assert!(migrate_goal_to_session(&*store, "parent", "child"));
    assert_eq!(load_goal(&*store, "parent").unwrap().status, "cleared");
    assert_eq!(load_goal(&*store, "child").unwrap().goal, "ship it");
    assert!(load_goal(&*store, "child").is_some());
    assert!(!migrate_goal_to_session(&*store, "parent", "child"));

    let mut direct = manager_with_goal("clear me", Some(2));
    assert_eq!(
        direct.remove_gate(1).unwrap_err(),
        "index out of range (1..0)"
    );
    direct.clear();
    assert!(direct.state().is_none());
    assert_eq!(
        direct.status_line(),
        "No active goal. Set one with /goal <text>."
    );
    clear_goal(&*store, "ghost");
}

#[test]
fn continuation_prompts_include_goal_contract_and_subgoals() {
    let mut manager = manager_with_goal("ship the feature", Some(4));
    let prompt = manager.next_continuation_prompt().unwrap();
    assert_eq!(
        prompt,
        CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", "ship the feature")
    );
    manager
        .set_contract(GoalContract {
            verification: "cargo test passes".to_owned(),
            ..GoalContract::default()
        })
        .unwrap();
    let contract_prompt = manager.next_continuation_prompt().unwrap();
    assert!(contract_prompt.contains("- Verification: cargo test passes"));
    assert!(
        contract_prompt.starts_with(
            &CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE
                .split("{contract_block}")
                .next()
                .unwrap()
                .replace("{goal}", "ship the feature")
        )
    );
    manager.clear();
    manager.set("with subgoals", Some(4), None).unwrap();
    manager.add_subgoal("add tests").unwrap();
    let subgoal_prompt = manager.next_continuation_prompt().unwrap();
    assert_eq!(
        subgoal_prompt,
        CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE
            .replace("{goal}", "with subgoals")
            .replace("{subgoals_block}", "- 1. add tests")
    );
    assert_eq!(
        manager.render_contract(),
        "(no completion contract — set one with /goal draft <objective> or inline field: value lines)"
    );
}

#[test]
fn judge_gates_continue_done_blocked_and_persist_reasons() {
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = captured.clone();
    let judge = FnGoalJudge(move |request: &GoalJudgeRequest<'_>| {
        capture.lock().unwrap().push(request.user_prompt());
        Ok(r#"{"verdict":"continue","reason":"next step"}"#.to_owned())
    });
    let gates = passthrough_gates();
    let mut manager = manager_with_goal("build it", Some(5));
    let decision = manager.evaluate_after_turn(&judge, &gates, "step one done", &[], 0);
    assert!(decision.should_continue);
    assert_eq!(decision.verdict, "continue");
    assert_eq!(
        decision.continuation_prompt.unwrap(),
        CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", "build it")
    );
    assert_eq!(manager.state().unwrap().turns_used, 1);
    assert_eq!(
        manager.state().unwrap().last_verdict.as_deref(),
        Some("continue")
    );
    let prompt = captured.lock().unwrap()[0].clone();
    assert!(prompt.contains("Goal:\nbuild it"));
    assert!(prompt.contains("step one done"));

    let done = static_judge(r#"{"verdict":"done","reason":"verified"}"#);
    let decision = manager.evaluate_after_turn(&done, &gates, "all tests pass", &[], 0);
    assert_eq!(decision.status.as_deref(), Some("done"));
    assert_eq!(decision.verdict, "done");
    assert_eq!(manager.state().unwrap().status, "done");
    assert!(!decision.should_continue);

    let mut manager = manager_with_goal("impossible", Some(5));
    let blocked = static_judge(r#"{"verdict":"blocked","reason":"cannot reach"}"#);
    let decision = manager.evaluate_after_turn(&blocked, &gates, "blocked", &[], 0);
    assert_eq!(decision.status.as_deref(), Some("paused"));
    assert_eq!(decision.verdict, "blocked");
    assert!(decision.message.contains("judged unachievable"));
    assert_eq!(manager.state().unwrap().status, "paused");
    assert!(
        manager
            .state()
            .unwrap()
            .paused_reason
            .as_deref()
            .unwrap()
            .contains("judged unachievable")
    );
}

struct FlakyJudge {
    calls: Mutex<u32>,
    transport: bool,
}

impl GoalJudge for FlakyJudge {
    fn judge(&self, _request: &GoalJudgeRequest<'_>) -> Result<String, JudgeError> {
        *self.calls.lock().unwrap() += 1;
        if self.transport {
            Err(JudgeError::transport("boom"))
        } else {
            Ok("not json".to_owned())
        }
    }
}

#[test]
fn consecutive_judge_failures_auto_pause_at_their_thresholds() {
    let gates = passthrough_gates();
    let mut manager = manager_with_goal("goal", Some(20));
    let judge = FlakyJudge {
        calls: Mutex::new(0),
        transport: false,
    };
    let d1 = manager.evaluate_after_turn(&judge, &gates, "reply 1", &[], 0);
    assert!(d1.should_continue);
    let d2 = manager.evaluate_after_turn(&judge, &gates, "reply 2", &[], 0);
    assert!(d2.should_continue);
    let d3 = manager.evaluate_after_turn(&judge, &gates, "reply 3", &[], 0);
    assert!(!d3.should_continue);
    assert_eq!(d3.status.as_deref(), Some("paused"));
    assert_eq!(manager.state().unwrap().consecutive_parse_failures, 3);
    assert!(
        manager
            .state()
            .unwrap()
            .paused_reason
            .as_deref()
            .unwrap()
            .contains("unparseable")
    );

    let mut manager = manager_with_goal("goal", Some(20));
    let judge = FlakyJudge {
        calls: Mutex::new(0),
        transport: true,
    };
    for _ in 0..4 {
        let decision = manager.evaluate_after_turn(&judge, &gates, "reply", &[], 0);
        assert!(decision.should_continue);
    }
    let decision = manager.evaluate_after_turn(&judge, &gates, "reply", &[], 0);
    assert_eq!(decision.status.as_deref(), Some("paused"));
    assert_eq!(manager.state().unwrap().consecutive_transport_failures, 5);
    assert!(
        manager
            .state()
            .unwrap()
            .paused_reason
            .as_deref()
            .unwrap()
            .contains("unreachable")
    );
}

#[test]
fn quality_gates_short_circuit_judge_and_bound_retries_and_budget() {
    let judge_calls = Arc::new(Mutex::new(0u32));
    let judge_counter = judge_calls.clone();
    let judge = FnGoalJudge(move |_: &GoalJudgeRequest<'_>| {
        *judge_counter.lock().unwrap() += 1;
        Ok(r#"{"verdict":"done","reason":"ok"}"#.to_owned())
    });
    let failing = FnGateRunner(|command: &str, timeout: u64| {
        assert!(command.starts_with("exit ") || command == "true");
        assert_eq!(timeout, 300);
        GateResult {
            passed: false,
            exit_code: 5,
            output_tail: "broken output".to_owned(),
        }
    });
    let mut manager = manager_with_goal("ship", Some(5));
    manager.add_gate("exit 5", None, Some(1)).unwrap();
    let first = manager.evaluate_after_turn(&judge, &failing, "I think done", &[], 0);
    assert_eq!(first.verdict, "gate_failed");
    assert!(first.should_continue);
    assert!(*judge_calls.lock().unwrap() == 0);
    assert!(
        first
            .continuation_prompt
            .as_deref()
            .unwrap()
            .contains("exit 5")
    );
    assert!(
        first
            .continuation_prompt
            .as_deref()
            .unwrap()
            .contains("broken output")
    );
    assert_eq!(manager.state().unwrap().gates[0].attempts, 1);
    let second = manager.evaluate_after_turn(&judge, &failing, "still failing", &[], 0);
    assert_eq!(second.status.as_deref(), Some("paused"));
    assert!(second.message.contains("paused"));
    assert!(*judge_calls.lock().unwrap() == 0);

    let passing = FnGateRunner(|_: &str, _: u64| GateResult {
        passed: true,
        exit_code: 0,
        output_tail: String::new(),
    });
    let mut manager = manager_with_goal("ship", Some(5));
    manager.add_gate("true", None, None).unwrap();
    let first = manager.evaluate_after_turn(&judge, &failing, "attempt", &[], 0);
    assert_eq!(first.verdict, "gate_failed");
    let decision = manager.evaluate_after_turn(&judge, &passing, "finished", &[], 0);
    assert_eq!(decision.verdict, "done");
    assert_eq!(*judge_calls.lock().unwrap(), 1);
    assert_eq!(manager.state().unwrap().gates[0].attempts, 0);
    assert_eq!(manager.state().unwrap().gates[0].last_exit_code, Some(0));

    let mut manager = manager_with_goal("ship", Some(1));
    manager.add_gate("exit 1", None, Some(3)).unwrap();
    let decision = manager.evaluate_after_turn(&judge, &failing, "only turn", &[], 0);
    assert_eq!(decision.status.as_deref(), Some("paused"));
    assert!(decision.message.contains("turns used"));
    assert_eq!(manager.state().unwrap().status, "paused");

    // System gate runner executes a simple cross-platform shell command.
    let gate = GoalGate {
        command: "echo gate-ok".to_owned(),
        ..GoalGate::default()
    };
    let result = run_gate(&gate, &hermes_runtime::goal::SystemGateRunner);
    assert!(result.passed, "{result:?}");
    assert!(result.output_tail.contains("gate-ok"));
}

#[test]
fn wait_barriers_park_without_burning_turns_and_lift_on_probe_clock_or_age() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let probes = Arc::new(FakeProbes::new()); // mutable through Arc not possible; use fresh manager per probe state
    let mut manager = fixture("gb-live", store.clone(), clock.clone(), probes.clone());
    manager.set("ship it", Some(5), None).unwrap();
    assert!(
        manager
            .wait_on(4242, "CI")
            .unwrap_err()
            .contains("not alive")
    );
    assert!(manager.state().unwrap().waiting_on_pid.is_none());

    // Live pid: fake probes with pid alive.
    let probes_live = Arc::new(FakeProbes {
        alive_pids: HashSet::from([4242]),
        waiting_sessions: HashSet::new(),
        active_delegations: 0,
    });
    let mut manager = fixture(
        "gb-live2",
        store.clone(),
        clock.clone(),
        probes_live.clone(),
    );
    manager.set("ship it", Some(5), None).unwrap();
    manager.wait_on(4242, "CI green").unwrap();
    assert!(manager.is_waiting());
    let judge = FnGoalJudge(|_: &GoalJudgeRequest<'_>| -> Result<String, JudgeError> {
        panic!("judge must not be called while parked")
    });
    let gates = passthrough_gates();
    let decision = manager.evaluate_after_turn(&judge, &gates, "waiting", &[], 0);
    assert_eq!(decision.verdict, "waiting");
    assert!(!decision.should_continue);
    assert!(decision.message.contains("CI green"));
    assert_eq!(manager.state().unwrap().turns_used, 0);
    assert_eq!(manager.state().unwrap().status, "active");

    // Barrier aged past cap clears lazily even though pid is alive.
    clock.advance(MAX_BARRIER_WAIT_S + 1.0);
    assert!(!manager.is_waiting());
    assert!(manager.state().unwrap().waiting_on_pid.is_none());

    // Judge-driven wait on a dead pid continues instead of parking; live pid parks.
    let probes = Arc::new(FakeProbes {
        alive_pids: HashSet::from([777]),
        waiting_sessions: HashSet::new(),
        active_delegations: 0,
    });
    let mut manager = fixture("gb-judge", store.clone(), clock.clone(), probes);
    manager.set("ship PR", Some(10), None).unwrap();
    let wait_dead = FnGoalJudge(|_: &GoalJudgeRequest<'_>| {
        Ok(r#"{"verdict":"wait","wait_on_pid":4242,"reason":"remote"}"#.to_owned())
    });
    let decision = manager.evaluate_after_turn(&wait_dead, &gates, "started job", &[], 0);
    assert_eq!(decision.verdict, "continue");
    assert!(decision.should_continue);
    assert!(manager.state().unwrap().waiting_on_pid.is_none());

    let wait_live = FnGoalJudge(|_: &GoalJudgeRequest<'_>| {
        Ok(r#"{"verdict":"wait","wait_on_pid":777,"reason":"CI watcher"}"#.to_owned())
    });
    let decision = manager.evaluate_after_turn(&wait_live, &gates, "watching CI", &[], 0);
    assert_eq!(decision.verdict, "wait");
    assert!(!decision.should_continue);
    assert_eq!(manager.state().unwrap().waiting_on_pid, Some(777));
    assert!(manager.is_waiting());

    // Timed barrier with delegation early lift.
    let store2 = Arc::new(MemoryStateMeta::new());
    let clock2 = Arc::new(FakeClock::new(500.0));
    let probes2 = Arc::new(FakeProbes {
        alive_pids: HashSet::new(),
        waiting_sessions: HashSet::new(),
        active_delegations: 2,
    });
    let mut manager = fixture("gb-time", store2, clock2.clone(), probes2);
    manager.set("delegate", Some(5), None).unwrap();
    manager.wait_for_seconds(120, "backoff", 2).unwrap();
    assert!(manager.is_waiting());
    clock2.advance(119.0);
    assert!(manager.is_waiting());
    // Probes still report 2 active delegations; simulate lift by replacing clock past deadline.
    clock2.advance(2.0);
    assert!(!manager.is_waiting());
    assert_eq!(manager.state().unwrap().waiting_until, 0.0);

    // Session barrier.
    let store3 = Arc::new(MemoryStateMeta::new());
    let clock3 = Arc::new(FakeClock::new(50.0));
    let probes3 = Arc::new(FakeProbes {
        alive_pids: HashSet::new(),
        waiting_sessions: HashSet::from(["proc_abc".to_owned()]),
        active_delegations: 0,
    });
    let mut manager = fixture("gb-session", store3, clock3, probes3);
    manager.set("watch", Some(5), None).unwrap();
    manager
        .wait_on_session("proc_abc", "watch pattern")
        .unwrap();
    assert!(manager.is_waiting());
    assert!(manager.stop_waiting());
    assert!(!manager.stop_waiting());
}

#[test]
fn blocked_goal_evaluates_zero_turns_and_loop_heartbeat_gate_defers() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(10.0));
    let probes = Arc::new(FakeProbes::new());
    let mut manager = fixture("gate-session", store.clone(), clock, probes);
    assert!(!manager.blocks_idle_wakeup());
    manager.set("finish migration", Some(5), None).unwrap();
    assert!(manager.blocks_idle_wakeup());
    assert!(manager.goal_blocks_loop_tick());
    manager.wait_for_seconds(60, "CI", 0).unwrap();
    assert!(!manager.blocks_idle_wakeup()); // parked goals do not block loop/heartbeat ticks
    manager.pause("user-paused").unwrap();
    assert!(!manager.blocks_idle_wakeup());

    // Background process rendering reaches the judge prompt.
    let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let capture = captured.clone();
    let judge = FnGoalJudge(move |request: &GoalJudgeRequest<'_>| {
        *capture.lock().unwrap() = request.user_prompt();
        Ok(r#"{"verdict":"done","reason":"ok"}"#.to_owned())
    });
    let mut manager = manager_with_goal("watch CI", Some(5));
    let background = [BackgroundProcess {
        pid: Some(99),
        session_id: Some("proc_ci".to_owned()),
        command: "ci.sh".to_owned(),
        status: "running".to_owned(),
        uptime_seconds: Some(12),
        watch_patterns: Some("green".to_owned()),
        watch_hit: false,
        notify_on_complete: false,
        output_preview: "building".to_owned(),
    }];
    let decision =
        manager.evaluate_after_turn(&judge, &passthrough_gates(), "watching", &background, 1);
    assert_eq!(decision.verdict, "done");
    let prompt = captured.lock().unwrap().clone();
    assert!(prompt.contains("pid 99 / session proc_ci: ci.sh"));
    assert!(prompt.contains("watch_patterns=green"));
    assert!(prompt.contains("Active delegations: the agent has 1"));

    assert_eq!(goal_kick_prompt("ship it", "ship it"), "ship it");
    let long_goal = "x".repeat(420);
    assert_eq!(
        goal_kick_prompt(&long_goal, &long_goal),
        GOAL_ALREADY_SEEN_KICK
    );
    assert_eq!(goal_kick_prompt(&long_goal, "short"), long_goal);
}

struct MemorySession {
    id: SessionId,
    messages: Vec<Message>,
}

impl MemorySession {
    fn new(id: &str) -> Self {
        Self {
            id: SessionId::try_from(id.to_owned()).unwrap(),
            messages: Vec::new(),
        }
    }
}

#[async_trait]
impl Session for MemorySession {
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
        unreachable!("no tools in this test")
    }

    async fn finish_tool(&mut self, _result: &Message) -> Result<(), AdapterError> {
        unreachable!("no tools in this test")
    }
}

struct ScriptedModel {
    replies: std::collections::VecDeque<String>,
    seen_user_inputs: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn reply(
        &mut self,
        messages: &[Message],
        _output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let last_user = messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User { content } => Some(content.clone()),
                _ => None,
            })
            .unwrap_or_default();
        self.seen_user_inputs.lock().unwrap().push(last_user);
        let reply = self
            .replies
            .pop_front()
            .ok_or_else(|| std::io::Error::other("script ran out of replies"))?;
        Ok(ModelReply::Text {
            chunks: vec![reply],
            reasoning: Vec::new(),
        })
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
        Ok("{}".to_owned())
    }
}

#[tokio::test]
async fn fake_model_auto_continuation_runs_until_judge_done_and_persists() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let probes = Arc::new(FakeProbes::new());
    let mut manager = fixture("auto-session", store.clone(), clock, probes);
    manager.set("finish feature", Some(5), None).unwrap();
    let judge_calls = Arc::new(Mutex::new(0u32));
    let judge_counter = judge_calls.clone();
    let judge = FnGoalJudge(move |request: &GoalJudgeRequest<'_>| {
        let mut calls = judge_counter.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            assert!(request.last_response.contains("step one"));
            Ok(r#"{"verdict":"continue","reason":"one more step"}"#.to_owned())
        } else {
            assert!(request.last_response.contains("all done"));
            Ok(r#"{"verdict":"done","reason":"verified"}"#.to_owned())
        }
    });
    let gates = passthrough_gates();
    let mut session = MemorySession::new("auto-session");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut model = ScriptedModel {
        replies: ["step one", "all done"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        seen_user_inputs: seen.clone(),
    };
    let (events, mut receiver) = mpsc::channel::<TurnEvent>(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let outcome = hermes_runtime::goal::run_goal_auto_continuation(
        &mut session,
        &mut model,
        &NoopTools,
        &mut manager,
        &judge,
        &gates,
        TurnInput::New("do the feature".to_owned()),
        events,
        CancellationToken::new(),
        5,
        || TurnLimits {
            max_model_calls: 4,
            timeout: Duration::from_secs(5),
            compaction: None,
            max_input_tokens: None,
        },
        &[],
    )
    .await
    .unwrap();
    drain.await.unwrap();
    assert_eq!(outcome.turns_run, 2);
    assert_eq!(outcome.final_response, "all done");
    assert_eq!(outcome.status.as_deref(), Some("done"));
    let verdicts: Vec<&str> = outcome
        .decisions
        .iter()
        .map(|decision| decision.verdict.as_str())
        .collect();
    assert_eq!(verdicts, ["continue", "done"]);
    assert_eq!(*judge_calls.lock().unwrap(), 2);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "do the feature".to_owned(),
            CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", "finish feature"),
        ]
    );
    let persisted = load_goal(&*store, "auto-session").unwrap();
    assert_eq!(persisted.status, "done");
    assert_eq!(persisted.turns_used, 2);
    assert_eq!(persisted.last_verdict.as_deref(), Some("done"));
    let raw = store.get(&meta_key("auto-session")).unwrap().unwrap();
    assert!(raw.contains("\"goal\":\"finish feature\""));
    // Saving through the helper keeps the same state_meta JSON shape.
    let mut copy = persisted.clone();
    copy.goal = "copy".to_owned();
    assert!(save_goal(&*store, "copy-session", &copy));
    assert_eq!(load_goal(&*store, "copy-session").unwrap().goal, "copy");
}

#[test]
fn async_judge_evaluates_gates_and_draft_contract_reply_parses() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(1000.0));
    let probes = Arc::new(FakeProbes::new());
    let mut manager = fixture("async-session", store, clock, probes);
    manager.set("ship it", Some(4), None).unwrap();
    manager.add_gate("true", None, None).unwrap();
    let gates = passthrough_gates();
    let judge = FnAsyncGoalJudge(|system: String, prompt: String| async move {
        assert!(system.contains("strict judge"));
        assert!(prompt.contains("Goal:\nship it"));
        assert!(prompt.contains("done work"));
        Ok::<String, JudgeError>(r#"{"verdict":"done","reason":"verified"}"#.to_owned())
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let decision =
        runtime.block_on(manager.evaluate_after_turn_async(&judge, &gates, "done work", &[], 0));
    assert_eq!(decision.verdict, "done");
    assert_eq!(decision.status.as_deref(), Some("done"));
    assert!(decision.message.contains("Goal achieved"));
    assert_eq!(manager.state().unwrap().gates[0].last_exit_code, Some(0));
    assert_eq!(manager.state().unwrap().turns_used, 1);

    // A park/lift cycle returns a continuation prompt once.
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(1000.0));
    let probes = Arc::new(FakeProbes::new());
    let mut manager = fixture("parked-session", store, clock.clone(), probes);
    manager.set("parked goal", Some(4), None).unwrap();
    manager.wait_for_seconds(30, "backoff", 0).unwrap();
    assert!(manager.take_parked_resume().is_none());
    clock.advance(31.0);
    let prompt = manager.take_parked_resume().unwrap();
    assert!(prompt.contains("parked goal"));
    assert!(manager.state().unwrap().waiting_until == 0.0);
    assert!(manager.take_parked_resume().is_none());

    assert!(DRAFT_CONTRACT_SYSTEM_PROMPT.contains("outcome"));
    assert!(draft_contract_prompt("ship the API").contains("Objective:\nship the API"));
    let contract = parse_drafted_contract(
        r#"{"outcome":"API shipped","verification":"cargo test","constraints":"no unsafe","boundaries":"src","stop_when":"blocked"}"#,
    )
    .unwrap();
    assert_eq!(contract.outcome, "API shipped");
    assert_eq!(contract.verification, "cargo test");
    assert!(parse_drafted_contract("{}").is_none());
    assert!(parse_drafted_contract("not json").is_none());
}
