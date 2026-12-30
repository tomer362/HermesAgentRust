# Goals runtime, heartbeat gates and tool argument/deferral parity notes

Bounded port of upstream `403e21026342e4fb5856fee10926213e10b9e678` from
`hermes_cli/goals.py`, the goal side of `hermes_cli/loops.py`, `hermes_cli/heartbeat.py`,
`tools/arg_coercion.py`, `tools/arg_validation.py`, `agent/conversation_loop.py`
(`_suggest_tool_name` / `_invalid_tool_name_error_content`), `tools/calls.py` tool-search
dispatch and `tools/deferral.py` / `tools/tool_search_catalog.py`.

## Runtime goal controller (`crates/runtime`)

- `runtime::goal`: persistent `GoalState` / `GoalGate` / `GoalContract` with upstream JSON field
  names (`goal:<session_id>` `state_meta` rows load unchanged, including legacy rows without
  subgoals/gates/contract), `parse_contract`, `parse_judge_response` (fenced JSON, legacy
  `{"done": bool}`, WAIT session/pid/seconds targets, wait-without-target downgrade), continuation
  prompt templates and `goal_kick_prompt` paste-avoidance.
- `GoalManager` uses injectable `GoalJudge` (`FnGoalJudge`, `UnavailableGoalJudge`),
  `GateRunner` (`FnGateRunner`, cross-platform `SystemGateRunner`), `Clock`
  (`FakeClock`/`SystemClock`), `GoalProbes` (`FakeProbes`, fail-safe `UnavailableProbes`,
  local `SystemProbes`) and `StateMetaStore` (`MemoryStateMeta`, SQLite adapter).
  Evaluation runs quality gates before the judge (failing gate short-circuits the judge and feeds
  its bounded output tail back as the continuation prompt; retry exhaustion pauses; the turn
  budget still bounds gate retries), fails open on judge API/parse errors, auto-pauses after 3
  consecutive parse failures or 5 consecutive transport failures, pauses on BLOCKED, marks DONE,
  and exposes the upstream loop gate (`goal_blocks_loop_tick` / `blocks_idle_wakeup`: active,
  unparked goals defer `/loop` and heartbeat idle wakeups).
- Wait barriers park on pid/session/timed deadlines without burning turns or calling the judge,
  lazily clear when satisfied, cap pid/session barriers at 30 minutes, lift timed delegation waits
  when live delegations drop, and reject dead pids. `migrate_goal_to_session` copies to a child
  and clears the parent.
- `run_goal_auto_continuation` drives real runtime turns with an injected model/judge/gates,
  bounded by the goal budget and caller continuation cap; cancellation pauses the goal.
- `runtime::heartbeat`: `HeartbeatState` / `HeartbeatManager` with interval parsing/formatting
  (`MIN_INTERVAL_SECONDS = 60`), durable `heartbeat:<session_id>` rows, due/re-anchor/coalesce,
  stale-manager compare-and-set, `abandon_fire`, and compression migration.
- `runtime::state_meta::StateMetaStore` is the shared persistence seam; `runtime::clock` holds
  the real/fake clocks used by goal and heartbeat tests.
- **Atomic claims**: `StateMetaStore::replace(key, expected, value)` implements upstream's
  compare-and-set (`state_meta.replace`) with atomic implementations over `MemoryStateMeta`
  and `SqliteStateMeta` (SQLite `IMMEDIATE` transaction, `state_meta_replace_sync`). Loop tick
  fire/complete/abandon/stop writes and heartbeat fire/abandon writes use it, so a stale
  manager never overwrites a stop, replacement or another driver's claim; tests cover
  conflicting loop/heartbeat managers on SQLite and direct expected-mismatch semantics.

## Persisted goal integration (`crates/sqlite`, `crates/cli`, `crates/rpc`)

- `hermes_sqlite::SqliteStateMeta` implements `StateMetaStore` synchronously over
  `sessions.sqlite3.state_meta`; `state_meta_set_sync` and `state_meta_list_prefix` share the
  existing row shape/table with CLI/RPC goal rows and heartbeat rows.
- CLI `/goal` and RPC `/goal` gained `wait <pid> [reason]`, `unwait`, `gate
  [list|add <cmd>|remove <N>|clear]`, inline completion-contract parsing on set, waiting fields in
  status/show, and clearing wait barriers on pause/resume. RPC `session.control` gained
  `goal.wait`, working `goal.unwait`, `gate.add`, `gate.remove`, `gate.clear` and exposes waiting
  fields in the goal snapshot. Existing pause/resume/clear/subgoal behavior and output remain.
- Existing CLI/RPC goal writes still go through `state_meta`, so rows written by the runtime
  `GoalManager` and the surfaces interoperate.

## Tool coercion, validation and fuzzy suggestions (`crates/tools`)

- `arg_coercion`: schema-guided string→integer/number/boolean/array/object coercion, nullable
  `"null"`, bare scalar→one-element array wrapping (JSON-array strings parsed first), recursive
  JSON-string normalization inside containers, local `$ref` resolution with pointer/percent
  escapes, invalid `~` escapes left unresolved, external/cyclic refs preserved, and
  string-typed JSON-looking fields preserved. Applied before every handler in the dispatcher.
- `arg_validation`: missing-required-argument refusal before the handler runs (naming enum
  choices and valid parameters), built-in unknown-argument `_warning` flagging on JSON results,
  third-party closed-schema (`additionalProperties: false`) refusal with `arguments` unwrap hint,
  and a bounded schema validator (type/required/enum/const/additionalProperties/items/
  anyOf/oneOf/allOf) for deferred calls. `ToolEntry` gained upstream-style `compat_args` and
  `self_checked_args` (memory flat shape, skill_manage flat ops, search_files files mode,
  clarify/questions, react_to_message/emoji, TTS provider keys, delegate_task legacy single task,
  terminal/execute_code compat keys, vision question; kanban tools self-check required keys).
- `tool_names`: folded-name reorder match, normalized LCS similarity >= 0.7 with tie suppression,
  registered-but-withheld no-hint error, blank-name anti-XML-echo error, and "Did you mean"
  suggestions in dispatcher prepare errors.
- `deferral`: opt-in `ToolSearchConfig` (tri-state enabled, clamped search/listing limits,
  explicit `defer` list, curated default list), `ToolCatalog` deterministic keyword/source-aware
  search + describe, bridge schemas for `tool_search`/`tool_describe`/`tool_call`, batch/legacy
  entry normalization, single-local-call enforcement, wrong-door and bare-suffix suggestions,
  session-scope error messages, and deferred-call required/type/enum schema validation after
  coercion. Dispatcher assembles bridge definitions, unwraps `tool_call` through `prepare`/
  approvals/effect checks (`is_terminal`, `external_request`, `profile_for_approval`,
  `uses_native_write_policy`, `approve_terminal`, `approve_external`) and dispatches the real
  tool. Coercion/validation/suggestions flow automatically through RPC `ProfileTools` and CLI
  `InteractiveTools` because both delegate to `Tools`.

## Tests added

- `crates/runtime/tests/goal_controller.rs`: judge response shapes, contract parsing/legacy rows,
  lifecycle/persistence/subgoals/gates/migration, continuation prompts, fake judge gates,
  parse/transport auto-pause thresholds, gate short-circuit/retry/budget/SystemGateRunner, fake
  clock/probe wait barriers (pid/session/timed/delegation/age cap), BLOCKED/background prompt,
  loop/heartbeat idle gate, and a fake-model auto-continuation run to DONE with persisted state.
- `crates/runtime/tests/heartbeat.rs`: interval parsing/formatting, state round-trip/due anchor,
  manager lifecycle/bad input, due fire/coalesce/abandon, stale-manager stop race, resume
  re-anchor, migration (no sleeps).
- `crates/sqlite/tests/state_meta_goals.rs`: `SqliteStateMeta` goal/heartbeat persistence with
  `goal:`/`heartbeat:` rows, legacy async `state_meta_set`/`state_meta_get` interop, prefix
  listing, evaluation persisting DONE, and atomic `replace` CAS semantics with competing
  loop/heartbeat managers.
- `crates/tools/tests/arg_coercion_validation.rs`: coercion helpers/nested/refs/nullable/wrap,
  bounded schema validator, dispatcher coercion/missing-required/closed-refusal/unknown warning,
  fuzzy unknown-tool suggestions.
- `crates/tools/tests/tool_deferral.rs`: config parsing/opt-in YAML, deferrability rules, bridge
  definitions/search/describe/call roundtrip, deferred-call validation/wrong-door/batch errors,
  effect/approval unwrapping, deterministic source-aware search.
- `crates/cli/tests/interactive_chat.rs`: fixture-model tool call coercion and unknown-name fuzzy
  suggestion through the real interactive binary.
- `crates/cli/tests/slash_parity.rs`: `/goal wait`, `unwait`, `gate`, parked status and invalid
  wait input.
- `crates/rpc/tests/method_coverage.rs`: inline contract, `/goal gate`, `/goal wait/status/unwait`,
  and `session.control` gate actions.

## Gaps / intentional deviations

- **No production auxiliary goal-judge client**: historical gap closed by
  `docs/parity/AUX_GOAL_DRIVERS_PARITY.md`: `AuxiliaryTaskClient` routes `auxiliary.goal_judge`
  through the existing auxiliary resolver and CLI/RPC auto-continuation now evaluates
  judge/gates/draft/`--until`; remaining auxiliary-client gaps (per-call `max_tokens`,
  fallback chains, gateway pollers) are listed there.
- **Heartbeat/loop surface commands**: historical gap closed by
  `docs/parity/AUX_GOAL_DRIVERS_PARITY.md`: `/heartbeat` and `/loop` slash commands, CLI/RPC
  idle drivers, loop/heartbeat auto-continuation and RPC `session.control` loop/heartbeat
  actions/snapshots are wired, with platform routing/cross-process drivers still bounded to the
  in-process surfaces described there.
- **Tool Search config is explicit opt-in**: profiles must set `tools.tool_search` in
  `config.yaml`; the shipped defaults do not activate deferral so existing eager tool lists and
  pins are unchanged (upstream defaults to `auto`). When activated, listings are a simple bounded
  name/description list rather than the full tiered BM25 manifest, and hosted connector search
  batches/`connectors__` dispatch are not ported; local bridge calls, schema loading/validation,
  approvals and scope checks are.
- **Deferred call schema validation is bounded**: required/type/enum/const/additionalProperties/
  array item/union checks replace the Python `jsonschema` dependency; built-in handler upper
  limits (maximum/maxItems) remain with the handler, and unavailable validators fail open.
- **Process/session probes**: `SystemProbes` checks local pid liveness via `kill -0`/`tasklist`;
  session-barrier and delegation probes stay fail-safe until a process-registry probe is wired.
  Quality gate execution uses a bounded polling timeout of the child process.
