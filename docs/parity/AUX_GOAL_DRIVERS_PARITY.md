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
  native overrides, `api_mode`/`transport`) plus `model`, `timeout`, `max_tokens`,
  `reasoning_effort`, `extra_body`, `enabled`, ordered `fallback_chain` entries (each a complete
  route with its own optional `timeout`) and clamped `auxiliary.transient_retries` (0..=6).
  `parse_task_settings` reads raw documents; `task_settings_for_profile` layers the shipped
  defaults (`auxiliary.goal_judge.timeout: 60`), expands env references and resolves profile
  vault secret references (`${secret:...}` / `${vault:...}`).
  `parse_task_settings_with_plugins` / `task_settings_for_profile_with_plugins` layer
  plugin-registered task defaults and read-time `inherit_from` resolution
  (`hermes_config::auxiliary_task::auxiliary_task_config`) into the same settings shape.
- `crates/config/src/automation.rs` parses `goals.max_turns` and `loops.{min_interval_seconds,
  max_ticks,self_paced_floor_seconds,self_paced_ceiling_seconds}` with upstream defaults and
  floors.
- `crates/providers/src/auxiliary_client.rs` adds `AuxiliaryTaskClient` / `call_task_text`, a
  production one-shot task caller used for the goal judge (`goal_judge` task), `/loop --until`
  and `/goal draft`, MCP sampling and other auxiliary task callers. It:
  - resolves a task-owned route through the existing `providers::auxiliary::resolve_for_native`
    seam, so named custom providers (`key_cmd`, TLS, `extra_body`, session affinity), OAuth
    providers (`nous`, `openai-codex`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`), builtin
    credential pools and provider environment keys keep their existing behaviour;
  - falls back to the profile's main route with `auxiliary.<task>.model` as the model override;
  - applies `AUXILIARY_<TASK>_API_KEY` as the task key when no task key is set, plus task
    `extra_body`, `reasoning_effort` (inheriting main reasoning when absent) and output caps:
    `complete_chat` uses `request.max_tokens` over `auxiliary.<task>.max_tokens`, and `complete`
    sends `auxiliary.<task>.max_tokens` (the goal judge task defaults to upstream's 4096-token
    verdict budget when unset) through `ChatModel`'s per-call output cap on all wire adapters;
  - accepts `with_plugin_tasks(...)` so plugin-registered task defaults and `inherit_from` routes
    resolve at call time through the plugin-aware settings path; CLI interactive chat loads the
    registrations from its `PluginHost`, and `RpcServer` exposes `with_plugin_tasks` for its
    embedder/host;
  - tries `auxiliary.<task>.fallback_chain` entries in order after a failed primary route (also
    rescuing a primary route that cannot resolve), using each entry's complete route and own
    timeout, recording usage under the successful fallback's model/provider, and preserving the
    primary error when the chain is exhausted or the failure is a request-shape rejection;
  - runs a bounded same-provider transient retry/backoff ladder from
    `crates/providers/src/auxiliary_recovery.rs`: typed transport/HTTP failure classification,
    exponential 1s→2s→4s→8s delays (`auxiliary.transient_retries`, default 2, clamped 0..=6), one
    same-credential retry for per-key 429s, and no retry once the per-candidate deadline is spent
    (the call timeout remains the outer bound); `complete`/`complete_chat` in-flight attempts
    are all bounded by the explicit or task timeout;
  - relies on the credential-pool binding for OAuth token refresh on auxiliary calls: expiring
    tokens refresh before the request and 401 responses refresh/rotate; `Binding::recover` now
    also treats xAI's refreshable 403 `unauthenticated:bad-credentials` as an auth referral so
    stored/pooled `xai-oauth` tokens refresh and retry the same route (persisting the rotated
    grant through the existing write-through), before falling through to `fallback_chain`;
  - bounds each request with `auxiliary.<task>.timeout` (default 30 s when unset) and returns the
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

### Compaction, background review and vision callers

- `crates/providers/src/auxiliary.rs` (`apply_for_native` / task settings) and
  `crates/providers/src/model.rs` wire compaction task settings into the summary route: task
  `max_tokens`, `extra_body`, `reasoning_effort`, the compression timeout (upstream 300 s floor)
  and ordered `fallback_chain` candidates (each with its own timeout). `ChatModel` holds the
  candidate list in attempt order, tries the next eligible candidate on access/transport/status
  failures, keeps the existing main-model retry when the configured summary fails, and bills the
  successful candidate's model/provider/base URL. Summary requests now carry the configured output
  cap on chat-completions (`max_tokens`/`max_completion_tokens`), Anthropic Messages
  (`max_tokens`), Responses (`max_output_tokens`), Bedrock Converse (`inferenceConfig.maxTokens`)
  and Gemini (`generationConfig.maxOutputTokens`).
- `crates/gateway/src/background_review.rs` reads `auxiliary.background_review` settings
  (`max_tokens`, `extra_body`, `reasoning_effort`, `timeout`) for the review fork on both its own
  route and the main route. `runtime::Model::max_output_tokens` records the configured base cap
  so `run_turn` preserves it across turn iterations while the truncation ladder still boosts and
  restores it.
- `crates/config/src/media.rs` parses `auxiliary.vision.max_tokens` and
  `crates/tools/src/vision_analyze.rs` forwards it on the OpenAI-compatible (`max_tokens` /
  `max_completion_tokens`), Anthropic (`max_tokens`, default 4096 preserved when unset) and
  Gemini (`generationConfig.maxOutputTokens`) request shapes.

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
- `crates/config` unit tests for task settings/secret refs, fallback-chain parsing,
  `transient_retries` clamping, plugin task defaults/`inherit_from` settings and goals/loops
  settings.
- `crates/providers/src/auxiliary_recovery.rs` unit tests for the retry policy/backoff schedule,
  failure classification and refreshable-auth detection.
- `crates/providers/src/auxiliary_client.rs` tests against loopback axum servers: named custom
  route with `key_cmd` + `extra_body`, builtin provider credential-pool lease, main-route
  fallback with a task model override, task/per-call `max_tokens` on the wire (including the
  goal judge 4096 default and settings override), `fallback_chain` multi-hop resolution/usage
  attribution/unavailable-primary rescue/request-rejection stop, transient 5xx retry ladder
  (zero-delay policy, no sleeps), plugin task defaults + read-time inheritance, stored OAuth
  token 401 refresh-and-retry, and xAI 403 `bad-credentials` pool-binding refresh.
- `crates/cli/tests/compaction.rs`: fallback-chain candidate selection, per-entry route/API key,
  task `max_tokens` on both the primary and fallback wire requests, and fallback usage billing.
- `crates/cli/tests/background_review.rs`: task `max_tokens` reaching the review request.
- `crates/tools/tests/media_tools.rs`: `auxiliary.vision.max_tokens` on OpenAI, Anthropic and
  Gemini vision request shapes.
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

- `auxiliary.<task>.max_tokens` now reaches the wire for one-shot auxiliary calls, compaction
  summaries, background review and vision. It is not applied to main-agent turn requests unless
  a caller configures a base cap; there is no per-task max-token cap on `model.max_tokens` turns.
- The production auxiliary client covers the task route resolver, main-route fallback, configured
  `fallback_chain`, bounded transient retry/backoff, plugin-registered task settings and OAuth
  token refresh through the credential-pool binding. It still does not port upstream's fast-model
  catalog choice, scheduled/unhealthy-provider quarantine cache, Nous paid-entitlement probe,
  model-catalog self-heal, parameter-strip recovery rungs (temperature/structured output/reasoning
  /max_tokens rejection retries), stream negotiation recovery, or the full main-route fallback
  walk (discovery chain). The main-route fallback builds through the auxiliary resolver
  (provider/base_url/model/custom/pooling) and does not replicate every runtime main-route
  feature (session source, cache tier/boundaries, runtime `default_headers`). Transient retries
  stop once the per-candidate deadline is consumed (upstream can spend another timeout window on
  a non-critical task); timeout-class adapter failures rely on that deadline rather than a
  separate critical-path list.
- Compaction wires task `fallback_chain` when `auxiliary.compression` names its own endpoint;
  when provider is `auto` the main-route summary model stays on the existing distinct-summary /
  main-model-retry path without a task fallback chain, and compaction does not run same-provider
  transient retries (the existing single main-model retry is preserved).
- Background review and vision read task `max_tokens` (and background review `extra_body`,
  `reasoning_effort`, `timeout`) but do not yet run the auxiliary client's `fallback_chain`,
  transient-retry ladder or OAuth refresh rungs; vision still uses its own provider wire
  implementation rather than `ChatModel`.
- Plugin task registrations reach `AuxiliaryTaskClient` through `with_plugin_tasks`; CLI
  interactive chat loads them from its plugin host, while RPC/gateway/background-review hosts
  require an embedder to call `RpcServer::with_plugin_tasks` (their default empty registry keeps
  built-in behavior). Plugin task registration still requires the external host-isolation plugin
  worker.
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
- `crates/providers/src/auxiliary_recovery.rs`
- `crates/runtime/src/automation.rs`
- `crates/runtime/src/loops.rs`
- `crates/runtime/tests/loops.rs`
- `crates/cli/tests/automation_drivers.rs`
- `crates/rpc/tests/automation_drivers.rs`
- `docs/parity/AUX_GOAL_DRIVERS_PARITY.md`

Modified: `crates/config/src/lib.rs`, `crates/config/src/media.rs`,
`crates/runtime/src/lib.rs`, `crates/runtime/src/goal.rs`,
`crates/runtime/src/heartbeat.rs`, `crates/providers/src/lib.rs`,
`crates/providers/src/auxiliary.rs`, `crates/providers/src/model.rs`,
`crates/providers/src/model/{anthropic,bedrock,gemini,responses}.rs`,
`crates/providers/src/pool/binding.rs`, `crates/gateway/src/background_review.rs`,
`crates/tools/src/vision_analyze.rs`, `crates/tools/tests/media_tools.rs`,
`crates/cli/src/slash.rs`, `crates/cli/src/slash_registry.rs`,
`crates/cli/src/interactive.rs`, `crates/cli/src/main.rs`, `crates/cli/tests/compaction.rs`,
`crates/cli/tests/background_review.rs`, `crates/rpc/src/commands.rs`,
`crates/rpc/src/server.rs`, `crates/rpc/tests/method_coverage.rs`,
`crates/runtime/tests/goal_controller.rs`, `docs/parity/GOALS_TOOL_COERCION_PARITY.md`,
`docs/parity/PROVIDER_AUTH_COMPLETION_PARITY.md`, `docs/parity/MEDIA_SPEECH_PARITY.md`.

Moved/deleted: none at repository level.
