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
- **Durable delivery claim/ack**: terminal events are persisted before publication as
  `SubagentCompletionRecord` rows (status rows under `subagent.status.*`, completion rows under
  `subagent.completion.*`) with `pending`/`delivered`/`dropped` state, a lease-bound
  `claim_id`, bounded attempts (8) and claim/release/defer/drop/reopen transitions.
  `CompletionDelivery::deliver_event` reports `Accepted`/`Retry`/`Deferred`/`Dropped`;
  `replay_pending_completions` imports persisted rows on restart and offers pending,
  unclaimed rows (dropping rows past the 48h replay age). Manual
  claim/ack/release/defer/drop and `completion_record` inspect the same ledger.
- **Early per-task failure notices**: when one child of a still-running multi-task/grouped
  batch fails, an interim `async_delegation` event with `task_failure_notice: true`,
  `is_batch: true`, `n_tasks` and a single-entry `results` list is delivered immediately
  with `status: "running"`. Interim notices are redacted in-memory only and never claim,
  acknowledge or dedup the durable batch completion row.
- **Stale-runner heartbeat/stall sweep**: `BackgroundChildActivity` records progress touches
  and in-tool state with the registry clock; `sweep_stalled` (deterministic, driven by
  idle pollers/CLI loop or tests with a fake clock) marks a frozen child `stalling` after
  the idle (450s) or in-tool (1200s) threshold and cancels it, then force-finalizes a
  terminal `stalled` entry/event with structured stall metadata after the 120s grace window.
  `StallConfig` is injectable for tests; `list`/snapshots expose `seconds_since_progress`,
  `in_tool` and stall fields.
- **Automatic resume scheduler**: `AutoResumePolicy` + `auto_resume_tick` scan persisted
  status records marked `resumable` (gateway shutdown via `mark_resumable_shutdown`, or a
  crash of an already-resumed run still `running` on disk) and continue them through the
  normal owner-scoped continue path with `AUTO_RESUME_MESSAGE`. Attempts are counted before
  dispatch (max 2), a deadline (default 360 minutes) is enforced, spawn pause/capacity are
  respected, and exhausted/expired records converge to one failed completion delivery.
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
  preview, depth, resumable/auto-resume bookkeeping and resume spec under existing
  `state_meta` rows keyed `subagent.status.<subagent_id>`; durable completion delivery rows
  live under `subagent.completion.<delegation_id>` (`subagent.completion.*`). `SubagentJournal`
  gained `load`/`list` plus `record_completion`/`load_completion`/`list_completions`;
  `action='continue'` falls back to the newest durable record's resume spec after a restart
  (owner-scoped by parent session, depth/task index restored), while the retained in-process
  record stays first-choice. Malformed completion rows are ignored by replay listing.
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
- `delegation.worktree_isolation: true` (opt-in, `crates/tools/src/delegation/worktree.rs`)
  creates a git worktree per child at `<repo>/.worktrees/subagent-<id>` on branch
  `hermes-subagent/subagent-<id>`, runs the child's tools in that workspace and appends the
  worktree contract note to the child prompt. Git runs non-interactively with hooks/fsmonitor/
  pager/global config disabled. `WorktreeIsolator` is injectable; on result collection a
  clean zero-commit tree is pruned (branch deleted), work left behind keeps tree+branch, and
  failed probes mark the payload `inspection_failed`. Outside git or on failure it degrades
  silently to the shared workspace.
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
  `delegation.auto_resume` policy, and adds `/agents [list|tail|steer|stop|continue]` plus
  `/stop` for the session's live children. Completion notices are printed and queued for
  model re-entry as a follow-up turn (including while idle); `/new` and process close cancel
  live children. One-shot `chat -q` keeps the synchronous joined default (no registry;
  `background=true` falls back to the joined call).
- RPC `ProfileBackend` applies `delegation.auto_resume`, its idle poller sweeps stalled
  children, advances auto-resume and drains completion notices into a follow-up turn for
  idle sessions; `prompt.submit` still prepends pending notices at admission. The gateway
  HTTP server (`GatewayState` and `AgentTurnRunner`) now own a shared
  `GatewaySubagents` (`BackgroundSubagentRegistry` + `HostBackgroundRunner` + SQLite journal)
  wired into every prepared turn's `delegate_task` (`background=true` works over HTTP),
  prepends drained notices at admission, drains them on router idle polls and shares
  stall/auto-resume ticks. `delegate_task` background dispatch uses the host's
  `background_session_key` so router-keyed gateway notices route correctly.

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
  dispatch/continue while keeping list, durable completion claim/retry/restart replay/ack,
  early per-task failure notice (redacted, interim, not durable), stale-runner heartbeat/
  stalling/force-stall sweep, and restart auto-resume scheduler (resume + give-up).
- `crates/sqlite/tests/subagent_status.rs`: journal `load`/`list`, persisted depth, and
  durable completion row round-trip/malformed tolerance.
- `crates/tools/src/delegation/worktree.rs` + `crates/tools/tests/delegation_host.rs`:
  git worktree create/prune/keep-dirty and host wiring under `delegation.worktree_isolation`.
- `crates/rpc/tests/subagents.rs`: background subagent completion re-enters as a follow-up
  RPC model turn.
- `crates/gateway/src/api_server/mod.rs`: gateway-prepared turns install the shared
  background subagent registry so `delegate_task(action='list')` resolves over HTTP.

## Gaps / intentional deviations

- No worktree dirty-tree archive/restore flow (kept trees/branches stay in place) and no
  resumable worktree pinning; a `continue` creates no new worktree and runs in the shared
  workspace after a restart.
- Durable completion claims are in-process by design on the registry's state map with
  SQLite mirroring each transition; cross-process contention relies on the single per-profile
  registry/host rather than SQL row compare-and-set. Orphan sweeps and owner-liveness probes
  are not ported (restart replay covers pending rows).
- Auto-resume covers persisted `resumable` status records (clean gateway-shutdown records and
  crashed already-resumed runs) with the bounded attempt/deadline scheduler; upstream's richer
  rate-limit reset timing (`AUTO_AT`), resumable TTL/pin caps and supersession ledger are not
  ported, and CLI interactive does not mark active children resumable on exit (gateway does).
- Nested orchestrator children keep joined synchronous delegation: upstream's model-facing
  `_model_background_value` forces joined for depth > 0 because an orchestrator needs its
  workers' results inside its own turn. Their registry is not installed in child tools.
- Delegation provider plugin registry/backend selection and per-task provider parameters are
  not ported (`delegation.backend` is parsed and the dashboard can persist it, but spawn still
  uses the built-in default route).
- Gateway HTTP exposes `background=true` and prepends/drains notices at turn boundaries and
  router idle polls, but stateless HTTP has no idle session to wake for a completion; there
  are no HTTP background-delegation control endpoints beyond `delegate_task`'s actions.
- Child approval inheritance covers the inherited unattended `ApprovalContext`
  and `delegation.subagent_auto_approve`; parent interactive `/yolo` and live
  session grants are not forwarded into child tools.
