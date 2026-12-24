# Auxiliary goal judge and loop/heartbeat drivers

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/auxiliary_client.py` (`_resolve_task_provider_model`, `call_llm`),
`agent/auxiliary_task_config.py`, `hermes_cli/goals.py` (`judge_goal`, `draft_contract`,
`GoalManager.evaluate_after_turn`, wait barriers), `hermes_cli/loops.py`,
`hermes_cli/heartbeat.py`, `hermes_cli/goal_command.py`, `hermes_cli/cli_loops_mixin.py`,
`hermes_cli/cli_commands_mixin.py`, `gateway/run_goals.py`,
`gateway/slash_commands_goals.py`, `gateway/session_viewer_automation.py`,
`gateway/session_control_actions.py`, `tui_gateway/prompt_turn.py`,
`tui_gateway/session_notifications.py`, `tui_gateway/methods_session_control.py`, and
`session_rules/automation.py`, plus the upstream tests in `tests/hermes_cli/`
(`test_loops.py`, `test_loops_heartbeat_form.py`, `test_heartbeat.py`,
`test_goal_judge_timeout_config.py`, `test_goal_gates.py`). Current Rust seams inspected:
`crates/runtime/src/{goal,heartbeat,compaction,subagent}.rs`,
`crates/config/src/{auxiliary_task,model}.rs`, `crates/providers/src/auxiliary.rs`,
`crates/cli/src/{interactive,main,slash,slash_registry}.rs`,
`crates/rpc/src/{server,backend}.rs`, `crates/gateway/src/background_review.rs`, and
`docs/parity/{GOALS_TOOL_COERCION_PARITY,AGENT_RELIABILITY_PARITY}.md`.

This slice closes the two goal/loop gaps recorded in `GOALS_TOOL_COERCION_PARITY.md` while
keeping existing goal state rows, CLI/RPC output, injectable runtime fakes and the scripted
fixture paths intact.

## Implemented

### Production auxiliary task client (`hermes-config`, `hermes-providers`)

- `crates/config/src/auxiliary_config.rs` parses any `auxiliary.<task>` block into
  `AuxiliaryTaskSettings`: the task-owned route (`provider` non-`auto`, `base_url`/`api_key`,
  native overrides) plus `model`, `timeout`, `max_tokens`, `reasoning_effort`, `extra_body`
  and `enabled`. `parse_task_settings` reads raw documents; `task_settings_for_profile` layers
  the shipped defaults (`auxiliary.goal_judge.timeout: 60`), expands env references and resolves
  profile vault secret references (`${secret:...}` / `${vault:...}`).
- `crates/config/src/automation.rs` parses `goals.max_turns` and `loops.{min_interval_seconds,
  max_ticks,self_paced_floor_seconds,self_paced_ceiling_seconds}` with upstream defaults and
  floors.
- `crates/providers/src/auxiliary_client.rs` adds `AuxiliaryTaskClient` / `call_task_text`, a
  production one-shot task caller used for the goal judge (`goal_judge` task), `/loop --until`
  and `/goal draft`, and available to other auxiliary task callers. It:
  - resolves a task-owned route through the existing `providers::auxiliary::resolve_for_native`
    seam, so named custom providers (`key_cmd`, TLS, `extra_body`, session affinity), OAuth
    providers (`nous`, `openai-codex`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`), builtin
    credential pools and provider environment keys keep their existing behaviour;
  - falls back to the profile's main route with `auxiliary.<task>.model` as the model override;
  - applies `AUXILIARY_<TASK>_API_KEY` as the task key when no task key is set, plus task
    `extra_body` and `reasoning_effort` (inheriting main reasoning when absent);
  - bounds the request with `auxiliary.<task>.timeout` (default 30 s when unset) and returns the
    visible text from the reply. It implements `runtime::goal::AsyncGoalJudge` for hosts.
- `crates/runtime/src/lib.rs` exposes `complete_text` (one-shot reply collection with a bounded
  event channel), shared by the production client and testable without a turn loop.

### Runtime loops and idle automation (`hermes-runtime`)

- New `crates/runtime/src/loops.rs` ports `LoopState`, `LoopManager` and the `/loop`
  command surface: interval spellings (`30s`, `5m`, `2h`, `1h30m`, heartbeat's `1.5h`, `90min`,
  `1d`), `--times`, `--until`, `--forever`, `--later`, self-paced mode with timestamp-normalized
  digest backoff, `LOOP_COMPLETE` marker, compare-and-set tick claims (`queued_turn`),
  `fire_tick`/`abandon_tick`/`complete_tick`, `--until` judge (sync `GoalJudge` and async
  `AsyncGoalJudge`, fail-open, BLOCKED pauses), status line, persistence under
  `loop:<session_id>`, `list_active_loops`, `store_has_active_loop` (corrupt rows count as
  active), `migrate_loop_to_session`, and `dispatch_loop_command` including the saved-heartbeat
  row fallback and `/loop` controls reachable while a heartbeat exists beside a loop.
- New `crates/runtime/src/automation.rs` adds `AutomationDriver::poll_idle` (and helpers):
  a lifted parked-goal barrier resumes the goal first; an active, unparked goal defers both
  loop and heartbeat wakeups; a parked goal does not; otherwise the first due loop or heartbeat
  is claimed. Fake clock/store/probes tests cover deferral, barrier lift and coalescing.
- `crates/runtime/src/heartbeat.rs` gains `dispatch_heartbeat_command`
  (`/heartbeat every <interval> <prompt>` plus status/pause/resume/stop/help) and exposes the
  manager clock for deterministic heartbeat-style loop status lines.
- `crates/runtime/src/goal.rs` adds `AsyncGoalJudge` / `FnAsyncGoalJudge`,
  `GoalManager::evaluate_after_turn_async` (shared gate/verdict/pause/budget tail with the
  existing sync method), `GoalManager::take_parked_resume`, `DRAFT_CONTRACT_SYSTEM_PROMPT`,
  `draft_contract_prompt` and `parse_drafted_contract`.

### CLI (`hermes-cli`)

- `/loop` and `/heartbeat` are registered, ported slash commands (`slash.rs`,
  `slash_registry.rs`, `interactive.rs`) with upstream `/loop` output/controls/help and direct
  `/heartbeat` controls over the durable heartbeat row.
- The interactive input loop polls `AutomationDriver` while idle (before EOF and after every
  read timeout) and executes loop, heartbeat and lifted-goal-barrier turns with the upstream
  notice lines (`↻ /loop wakeup #N firing…`, `♥ heartbeat #N firing…`,
  `▶ Goal barrier lifted — resuming.`). Slash-command loop ticks dispatch through the slash
  router and complete the tick immediately. Real pending stdin lines still take priority over
  an idle wakeup.
- `run_one_turn` now returns the committed response. `execute_turn` runs a bounded chain of
  post-turn automation: active goals are judged through the production `goal_judge` route with
  `SystemGateRunner` (gates run before the judge, failing gate output becomes the continuation
  prompt), decisions print their notice lines, continuations run as real turns, `/loop` wakeup
  turns are completed with the response, and interrupted turns auto-pause the active goal /
  pending loop tick with the upstream copy.
- `/goal` now uses `goals.max_turns`, stops printing the old "judge unavailable" notice, runs
  `/goal draft <objective>` through the production auxiliary route, and preserves
  `wait`/`unwait`/`gate` status output and existing subgoal/goal control behaviour.

### RPC (`hermes-rpc`)

- `commands.rs` advertises `/loop` and `/heartbeat`; `run_slash_command` handles both against
  the same runtime managers and publishes `session.control.update`.
- `session.control.read` and `session.control.update` now include safe loop and heartbeat
  snapshots (allowlisted fields, `deferred_by_goal`, goal `wait_barrier`) and hash all three
  states into the revision. `session.control` implements `loop.pause|resume|stop` and
  `heartbeat.pause|resume|clear` instead of the old 4004 response.
- `prompt.submit` turns chain post-turn goal judging/gates and loop tick completion with
  `status.update` notices (`kind: goal|loop|heartbeat`), preempted by queued user prompts and
  completion notices; cancelled turns pause active goals/loop ticks.
- A per-server background idle poller (250 ms, held by a `Weak` so it exits with the server)
  drives due loop ticks, heartbeats and lifted goal barriers for idle live sessions; claimed
  wakeups roll back on admission failure. `/goal` and `/goal draft` use the production
  auxiliary client and no longer print the old judge-unavailable notice.

## Tests added / updated

- `crates/runtime/tests/loops.rs` (fake clock/store/probes, sync/async fake judges, no sleeps):
  interval/args parsing, state round-trip/old rows/migration/active scan, tick claims/caps/self-
  paced backoff/`--until` verdicts, `/loop` dispatch and heartbeat fallback controls,
  `/heartbeat` command surface, idle driver goal deferral/barrier lift/loop/heartbeat priority.
- `crates/runtime/tests/goal_controller.rs`: async judge evaluation through gates, parked
  barrier resume, draft prompt/reply parsing.
- `crates/config` unit tests for task settings/secret refs and goals/loops settings.
- `crates/providers/src/auxiliary_client.rs` tests against loopback axum servers: named custom
  route with `key_cmd` + `extra_body`, builtin provider credential-pool lease, and main-route
  fallback with a task model override.
- `crates/cli/tests/automation_drivers.rs` (scripted fixture main model + loopback judge
  server): `/loop` idle tick + `--times` completion, `/loop` controls + goal deferral note,
  `/heartbeat` controls + resumed due-tick driver, goal auto-continuation with judge/gates/
  notice output/transcript shape, and `/goal draft`.
- `crates/rpc/tests/automation_drivers.rs` (wire harness, scripted fixture + loopback judge):
  RPC goal auto-continuation notices/control snapshot/gate status and `/loop` + `/heartbeat`
  idle drivers producing fixture turns.
- `crates/rpc/tests/method_coverage.rs`: replaced the old 4004 heartbeat assertion with
  `/loop`/`/heartbeat` slash checks, control actions, and loop/heartbeat snapshots.

## Parity notes and gaps

- `auxiliary.<task>.max_tokens` is parsed and exposed in settings, but the port's `ChatModel`
  has no per-call output-cap override wired through every wire adapter, so it is not yet sent
  on the request. `reasoning_effort`, `extra_body`, timeout and task key env are applied.
- The production auxiliary client covers the task route resolver and main-route fallback; it
  does not port upstream's configured `fallback_chain`, transient-retry loop, plugin-registered
  task defaults/inheritance, fast-model catalog choice, or OAuth token refresh (the existing
  resolver's OAuth state/pool behaviour is unchanged). The main-route fallback builds through
  the auxiliary resolver (provider/base_url/model/custom/pooling) and does not replicate every
  runtime main-route feature (session source, cache tier/boundaries, runtime `default_headers`).
- The goal judge system prompt remains the port's existing concise prompt. Judge parse and
  transport failure auto-pause thresholds are unchanged; the async production path counts a
  missing/unreachable judge config as a transport failure and fails open until the threshold.
- CLI `/goal <text>` / `/goal resume` keep the port's existing behaviour of not immediately
  enqueuing a kickoff turn; continuation starts after the next committed turn, a lifted wait
  barrier, or a queue/wakeup. RPC likewise starts continuations after a prompt turn or idle
  barrier wake; `/goal resume` does not synthesize a turn by itself.
- CLI idle polling and the RPC background poller are in-process (CLI 50 ms select, RPC 250 ms
  interval); the RPC poller reads `state_meta` synchronously and is per-profile, with no
  gateway adapter routing, cross-process handoff, or route-pinned wakeups for messaging
  platforms. The gateway's own loop/heartbeat pollers are not wired in this slice.
- `/loop` platform routes are persisted when provided to the runtime API, but CLI/RPC pass no
  route (local-only behaviour); slash-loop tick dispatch on RPC runs the command and completes
  the tick with no model reply, while prompt-returning slash commands are not specially handled.
- `/heartbeat` in upstream is retired into `/loop … --later --forever`; this port keeps both
  surfaces: the direct command manages the durable `heartbeat:<session_id>` row/driver while
  `/loop … --later --forever` creates a quiet loop row.
- RPC control snapshots include the goal `wait_barrier` object and loop/heartbeat fields
  needed by clients; persisted timed barriers are projected without probing processes on read.

## Files

Added:

- `crates/config/src/auxiliary_config.rs`
- `crates/config/src/automation.rs`
- `crates/providers/src/auxiliary_client.rs`
- `crates/runtime/src/automation.rs`
- `crates/runtime/src/loops.rs`
- `crates/runtime/tests/loops.rs`
- `crates/cli/tests/automation_drivers.rs`
- `crates/rpc/tests/automation_drivers.rs`
- `docs/parity/AUX_GOAL_DRIVERS_PARITY.md`

Modified: `crates/config/src/lib.rs`, `crates/runtime/src/lib.rs`,
`crates/runtime/src/goal.rs`, `crates/runtime/src/heartbeat.rs`,
`crates/providers/src/lib.rs`, `crates/cli/src/slash.rs`,
`crates/cli/src/slash_registry.rs`, `crates/cli/src/interactive.rs`,
`crates/cli/src/main.rs`, `crates/rpc/src/commands.rs`, `crates/rpc/src/server.rs`,
`crates/rpc/tests/method_coverage.rs`, `crates/runtime/tests/goal_controller.rs`,
`docs/parity/GOALS_TOOL_COERCION_PARITY.md`.

Moved/deleted: none at repository level.
