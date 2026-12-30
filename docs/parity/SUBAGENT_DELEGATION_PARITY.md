# Subagent delegation depth parity notes

Bounded port of upstream `403e21026342e4fb5856fee10926213e10b9e678` from
`agent/subagents/{background,continuation,live_log,redaction,registry,toolsets}.py`,
`tools/delegate_task_tool.py`, `tools/delegate_tool_tasks.py` and the
`subagent.list` / `subagent.roster` / `subagent.tail` / `subagent.steer` /
`subagent.interrupt` side of `tui_gateway/methods_{subagents,session}.py`.

## Runtime background registry and delivery seam (`crates/runtime`)

- `runtime::subagent::BackgroundSubagentRegistry` owns live children, retained
  resumable records, grouped/joined completion units and an injectable
  `BackgroundSubagentRunner` + `Clock` + `CompletionDelivery` + `SubagentJournal`.
  Actions: `dispatch`, `list`, `steer`, `stop`, `continue_subagent`,
  `stop_all_for_session`, `cancel_all`, `tail`, `list_snapshot`, `roster_counts`,
  `wait_for_terminal` (watch-channel based, no sleeps).
- `HostBackgroundRunner` is the default runner backed by `SubagentHost`; it
  executes one task through `run_delegation_task` with a `SteerQueue` and optional
  resume session, and `DelegationHost::spawn` reopens an existing child session
  for `action='continue'`.
- Completion events use the existing `async_delegation` shape and render through
  the existing `completion_notices` formatter. Default delivery enqueues onto the
  shared `NoticeLifecycle`; `RecordingDelivery` is available for deterministic
  tests. Single events, consolidated batch events and per-group independent
  completion events are supported, with `missed_steer` on late steers.
- `LiveTranscriptWriter` writes redacted append-only logs under
  `<profile>/cache/delegation/live/<delegation_id>/task-<n>.log` with bounded
  tail reads. Background output/event/journal values are forced-redacted (schema
  verdicts are downgraded when redaction changes the summary).
- Synchronous `run_delegation` remains the default batch path; `background=true`
  is opt-in and only dispatches when a registry is installed. Task normalization,
  depth/concurrency checks, schema retry and joined result ordering are unchanged.

## Durable persistence (`crates/sqlite`)

- `subagent_status` / `SqliteSubagentJournal` persist status, exit reason, model,
  child session id, live transcript path, bounded transcript tail, summary/error
  preview, depth and resume spec under existing `state_meta` rows keyed
  `subagent.status.<subagent_id>`. `SubagentJournal` gained `load`/`list`; `action='continue'`
  falls back to the newest durable record's resume spec after a restart (owner-scoped by
  parent session, depth/task index restored), while the retained in-process record stays
  first-choice.
- **Spawn pause**: `BackgroundSubagentRegistry` owns an injectable `Arc<AtomicBool>`
  (`with_spawn_pause_flag`, `set_spawn_paused`, `is_spawn_paused`); new dispatches and
  continues fail closed with upstream's `Delegation spawning is paused...` message while
  list/steer/stop stay available. RPC `delegation.pause` shares the flag with the profile
  backend's registry, so the existing `delegation.pause|status` RPCs gate real spawns.
- Child lineage uses the existing `set_delegation_lineage` markers
  (`source='subagent'`, `parent_session_id`, `model_config._delegate_from` /
  `_subagent_id`); terminal/status transitions mirror `_delegate_status` onto the
  child session's `model_config`. No schema migration or new table is added.
- Malformed persisted status rows are ignored by listing; missing stores return
  empty.

## Child toolsets, redaction and approvals (`crates/tools`)

- `child_toolsets` keeps blocking delegation/clarify/memory/cronjob/kanban/
  messaging and also blocks the `project` toolset; orchestrators regain
  `delegation` only while depth remains.
- Children inherit the parent tool set's `ApprovalContext`; there is no human
  prompt in a child. `delegation.subagent_auto_approve` opts into approving
  external child calls; otherwise the inherited unattended mode decides
  (fail-closed by default). Parent `/yolo` session flags are not inherited.
- `redact_sensitive_value` recursively scrubs child summaries/errors, schema
  errors and tool-trace target metadata while preserving accounting/identity
  fields; spill files are force-redacted before writing. Runtime tool-trace URL
  targets and live transcripts use forced redaction.

## RPC and CLI wiring (`crates/rpc`, `crates/cli`)

- `ProfileBackend` installs a shared `DelegationHost` and persistent
  `BackgroundSubagentRegistry` into each turn's tools and shares it with the
  server slot. `RpcServer::with_subagent_registry` allows injection in tests.
- RPC methods: `subagent.list` (live + recent + persisted status rows),
  `subagent.roster` (active child counts per session), `subagent.tail` (bounded
  live/recent/persisted transcript tail), `subagent.steer` (queued/rejected),
  `subagent.interrupt` (found) and the bounded extension `subagent.continue`.
- Interactive `hermes chat` wires a registry with `SqliteSubagentJournal` and
  adds `/agents [list|tail|steer|stop|continue]` plus `/stop` for the session's
  live children. Completion notices are drained at turn boundaries and printed;
  `/new` and process close cancel live children. One-shot `chat -q` keeps the
  synchronous joined default (no registry; `background=true` falls back to the
  joined call).

## Tests added

- `crates/runtime/tests/subagent_background.rs`: fake-runner/fake-clock/
  fake-model coverage for dispatch, owner-scoped list/tail/steer/stop/continue,
  continue claiming, redacted default notice delivery, grouped/joined events,
  live transcript tails, steer delivery through a fake model tool loop, limits.
- `crates/sqlite/tests/subagent_status.rs`: state_meta status/tail round-trip,
  malformed-row tolerance, lineage marker preservation and `_delegate_status`.
- `crates/tools/tests/delegate_background.rs`: tool background/list/steer/
  continue actions, missing-registry refusal and sync joined fallback.
- `crates/tools/tests/delegation_host.rs`: child toolset blocking, approval
  inheritance/auto-approve, spill/trace redaction, existing-session resume.
- `crates/rpc/tests/subagents.rs`: stdio roster/list/tail/steer/interrupt/
  continue, validation errors, notice draining and ProfileBackend sync default.
- `crates/cli/tests/delegation_controls.rs`: `/agents`/`/stop` interactive
  wiring and child approval inheritance through the real CLI binary.
- `crates/runtime/tests/subagent_background.rs`: durable-journal continue after restart
  (ownership check, restored child session/resume spec), spawn pause blocking
  dispatch/continue while keeping list.
- `crates/sqlite/tests/subagent_status.rs`: journal `load`/`list` and persisted depth.

## Gaps / intentional deviations

- No stale-runner heartbeat/stall monitor, early per-task failure notice,
  durable delivery claim/ack, crash/restart auto-resume scheduler or worktree
  isolation. Durable status rows are readable/listed after restart and a record with a
  persisted resume spec can be continued via `action='continue'`, but records without a
  saved child session/resume spec still require re-dispatch.
- CLI drains completion notices at turn boundaries rather than waking an idle
  line-oriented prompt; it prints the rendered notice instead of automatically
  starting a fresh model turn. RPC emits no model re-entry for completion
  notices yet (they remain on the shared `NoticeLifecycle` seam).
- Background registry is wired into interactive CLI and RPC ProfileBackend; the
  gateway HTTP server still uses joined synchronous delegation, and nested
  orchestrator children keep joined delegation.
- Delegation provider plugin registry/backend selection and per-task provider
  parameters are not ported.
- Child approval inheritance covers the inherited unattended `ApprovalContext`
  and `delegation.subagent_auto_approve`; parent interactive `/yolo` and live
  session grants are not forwarded into child tools.
