# Kanban dispatcher, notifier, goal gate, artifacts and scratch workspace — parity notes

Branch: `feat/kanban-dispatcher-judge`. Upstream pinned at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`).

## Upstream inspected

- `hermes_cli/kanban_db_dispatch.py` (`DispatchResult`, `dispatch_once`,
  `_dispatch_lane_task`, `release_stale_claims` callers, `detect_stale_running`,
  `reconcile_orphaned_running`, `_record_task_failure`, `_default_spawn`, `run_daemon`)
- `hermes_cli/kanban_db_notify.py` (`add_notify_sub`, `list_notify_subs`,
  `unseen_events_for_sub`, `claim_unseen_events_for_sub`, CAS cursor advance/rewind,
  `record_notify_ping`, stale done-sub purge)
- `gateway/kanban_watchers.py`, `gateway/kanban_watchers_notifier.py`,
  `gateway/kanban_watchers_common.py`, `gateway/kanban_watchers_dispatcher.py`
- `hermes_cli/goals.py` (`judge_goal`, `run_kanban_goal_loop`) and
  `hermes_cli/kanban.py` / `tools/kanban_tools.py` goal handoff gates
- `hermes_cli/kanban_db_workspace.py` (scratch/dir/worktree resolution, managed
  scratch containment, shared workspace deferral, cleanup) and completion artifact
  staging in `hermes_cli/kanban_db.py`
- `hermes_cli/kanban_worker_preflight.py`, `kanban_worker_env.py`,
  `kanban_worker_log.py`, `kanban_owner_recovery.py`
- Tests: `tests/hermes_cli/test_kanban_goal_mode.py`,
  `test_kanban_review_lifecycle.py`, `test_kanban_reclaim_claim_lock_guard.py`,
  `test_kanban_dispatch_lock.py`, `test_kanban_db.py`, `test_kanban_notify.py`,
  `tests/gateway/test_kanban_notifier.py`, `tests/tools/test_kanban_tools.py`

## Implemented in this bounded port

### Durable store (`crates/sqlite`)

- `kanban_notify_subs` schema and `KanbanStore` subscription API:
  idempotent `add_notify_sub` (metadata merge, delivery-mode last-write-wins,
  owner backfill, cursor starts caught up at current max event), `list_notify_subs`,
  `remove_notify_sub`, `notify_cursor`, `unseen_events_for_sub`,
  atomic `claim_unseen_events_for_sub` under `BEGIN IMMEDIATE`, CAS
  `advance_notify_cursor`/`rewind_notify_cursor`, `record_notify_ping`, and
  `purge_stale_done_notify_subs` retention GC.
- Dispatcher primitives: `claim_task_at` / `claim_next_task_at` (priority DESC,
  created_at ASC; ready/review lanes), `list_dispatch_candidates`,
  `recover_stale_claims_at` (expired claim TTL, retry lane restoration, failure
  accounting and `gave_up` auto-block at the limit), `detect_stale_running_at`
  (no-heartbeat stale timeout), `reconcile_orphaned_running_at` (broken claim
  bookkeeping), `assign_default_assignee`, `record_worker_spawned`,
  `record_spawn_failure` (restore lane / release claim / `spawn_failed` event /
  circuit breaker), and `set_workspace_path`.
- Scratch workspace/artifact lifecycle: managed root computation
  (`HERMES_KANBAN_WORKSPACES_ROOT`, `<db-parent>/kanban/workspaces`,
  named-board root), strict-descendant lexical + resolved containment guard,
  `resolve_task_workspace` for `scratch`/`dir` (absolute path validation,
  creation), completion/review artifact validation and capped copy from managed
  scratch workspaces into `<db-parent>/kanban/attachments/<board>/<task>/`,
  metadata/payload rewrite, rollback cleanup of staged copies,
  `workspace_cleanup_deferred_shared` when another live task shares the path,
  and post-completion cleanup plus deferred parent cleanup.
- `complete_task` / `request_review` now emit promoted `artifacts` in their event
  payloads and clean up managed scratch workspaces after commit (best effort).
  Existing store/tool behavior is preserved for non-scratch artifacts and tasks.

### Gateway runtime (`crates/gateway`)

- `kanban_dispatch`: durable tick under a board-scoped file lock
  (`.kanban.db.dispatch.lock`), stale/orphan/stale-timeout recovery, `todo -> ready`
  promotion, concurrency / per-profile caps, dry-run planning, worker prompt
  assembly from `build_worker_context`, `HERMES_KANBAN_*` / `TERMINAL_CWD` env
  pins, goal-mode env flags, and an injectable async `KanbanWorkerRunner`.
  `LocalCommandWorkerRunner` launches the current Hermes binary (or configured
  `kanban.worker_command`) as `--state-dir <root> --profile <assignee> chat -q <prompt>`
  with the assignee's CLI toolsets plus `kanban` (minus `clarify`) and the task workspace
  as `--workspace` and cwd. Output is appended to `kanban/logs/<task>.log`, the worker gets
  its own process group on Unix and is reaped on exit. An assignee without a profile is a
  recorded spawn failure. `UnavailableWorkerRunner` fails closed.
- Scratch workspaces live inside Hermes state, which `Workspace::open` refuses. A worker may
  open only the managed scratch directory recorded for its own `HERMES_KANBAN_TASK`.
- `kanban_notify`: notifier tick claiming terminal events per subscription, formatting
  event pings, delivering through `PlatformMessenger::send_notification`, uploading
  completed/review artifacts through `PlatformMessenger::upload_artifact`, ping
  checkpoints, failure retry with cursor rewind, dead-subscription drop after
  consecutive failures, and archived-task unsubscribe.
- `PlatformMessenger` gained defaulted notification/artifact hooks (existing fakes
  keep compiling; artifact upload defaults to fail-closed unsupported).
  `GatewayMessenger` implements both against connected `Platform` adapters, merging
  delivery metadata/thread ids and using `Platform::send_media` for uploads.
- `GatewaySettings.kanban` parses the `kanban.*` runtime keys. Both gateway watcher
  loops are **explicit opt-in** (`kanban.dispatch_in_gateway` /
  `kanban.notify_in_gateway`, or `HERMES_KANBAN_DISPATCH_IN_GATEWAY` /
  `HERMES_KANBAN_NOTIFY_IN_GATEWAY`) and are spawned from `serve.rs` only when enabled;
  they never block shutdown and a failed tick is logged without killing the loop.

### Goal-mode judge gate (`crates/tools`)

- New `kanban_goal` module: `GoalJudge` trait, `GoalVerdict` / `GoalJudgement`,
  `UnavailableGoalJudge`, `FnGoalJudge` closure adapter, goal/evidence rendering and
  `enforce_goal_gate`.
- `kanban_complete` and `kanban_request_review` gate `goal_mode` cards before any
  store mutation. `Tools::with_kanban_goal_judge` / `set_kanban_goal_judge` inject a
  judge (also carried through context refresh). As upstream, the gate is enforced only
  when a judge is reachable: no judge or a judge error/transport failure logs a warning
  and allows the handoff. `continue`, `wait` and `blocked` reject with guidance and leave
  the task untouched. Non-goal cards skip the judge unchanged.
- Existing goal-mode block/schedule restrictions are preserved.
- Production goal judge: `ProductionGoalJudge` in `kanban_goal.rs` routes the async gate
  (`GoalJudge::judge_async` / `enforce_goal_gate_async`) through the shared
  `AuxiliaryTaskClient` on the `goal_judge` task (config provider/model/base_url/timeout/
  fallback chain), parses both `{"verdict": ...}` and legacy `{"done": bool}` JSON replies
  with fail-open `continue` on malformed output and wait-without-target downgrade to
  continue, and is installed by default in registry/dispatcher-built Kanban tools while
  `with_kanban_goal_judge`/`set_kanban_goal_judge` keep deterministic injection. Judge
  transport errors remain fail-open warnings, preserving the upstream no-wedge contract.

### Worktree workspaces (`crates/sqlite`)

- `kanban_workspace.rs` adds an injectable `GitRunner` seam (`SystemGitRunner` production,
  deterministic fake in tests) and `resolve_task_workspace_with_git`: worktree kinds anchor
  at a repo root (`<repo>/.worktrees/<task-id>` on branch `wt/<task-id>`), reuse an existing
  linked checkout on the task's own branch, fall back to the canonical worktree when a
  decomposed child inherits a sibling's checkout, reuse an existing branch without `-b`,
  refuse non-absolute/non-repo paths and missing board default workdirs, and persist the
  resolved workspace path. `cleanup_workspace_after_terminal_with_git` removes linked
  worktrees only when clean and every commit is reachable from a remote-tracking ref,
  deletes only the auto-generated `wt/<id>` branch, defers when another live task shares
  the path, and checks active children.

### Dispatcher supervision (`crates/gateway`)

- `kanban_supervision.rs` adds the injectable `WorkerProcessProbe` seam
  (`SystemProcessProbe` production with Linux `/proc` start-time fingerprints and
  cross-platform liveness/termination commands; `UnavailableProcessProbe` legacy default)
  and a deterministic pure `respawn_guard_reason` guard (recent auth/quota blocker,
  `rate_limited` cooldown, `recent_success` unless requeued, `active_pr` unless handed off
  after the newest PR comment; review lane skips the last two).
- `dispatch_tick_with_probe` extends live-worker claims via `extend_worker_claim_at`,
  grants a crash grace window and reclaims dead/recycled PIDs as `crashed`, enforces
  per-task `max_runtime_seconds` with termination (`timed_out`), counts both against the
  failure breaker (auto-block/`gave_up`), records the PID start-time fingerprint on spawn,
  and reports `crashed`/`timed_out`/`extended_claims`/`respawn_guarded`. Existing
  `dispatch_tick` keeps the legacy no-probe default; CLI tick/daemon and the gateway
  watcher opt into the production supervision flags + `SystemProcessProbe`.

### CLI (`crates/cli`)

- New `hermes kanban tick --enable-dispatcher-tick` (plus `--dry-run`, `--now`,
  caps, failure limit, claim TTL, stale timeout, default assignee, review toggle,
  worker program, `--json`) and bounded
  `hermes kanban daemon --enable-dispatcher-daemon --max-iterations N` with fake
  clock stepping (`--now` + `--interval-seconds`) or real sleeps. Both honor ESTOP
  and use the shared gateway tick. Explicit opt-in flags are required by clap.

## Deterministic tests added

- `crates/sqlite/tests/kanban_lifecycle.rs`: fake-clock claims/expiry/recovery,
  review-lane restoration, orphan reconciliation, no-heartbeat stale detection,
  notify subscription/cursor CAS/rewind/purge, scratch artifact staging before
  cleanup, review handoff staging, outside-scratch preservation, missing-artifact
  fail-closed rollback, shared workspace deferral, path/worktree policy.
- `crates/tools/tests/kanban_goal_gate.rs`: missing/unreachable judge allows
  completion/review, continue/wait/blocked verdicts reject, injected fake judge goal/evidence capture
  and `done` allow, non-goal bypass.
- `crates/gateway/tests/kanban_runtime.rs`: fake worker runner prompt/env/pid
  handoff, concurrency cap, stale reclaim respawn with new run, spawn-failure
  accounting/auto-block, tick lock contention, dry-run/review planning, fake
  platform messenger notification + artifact upload/cursor, failure rewind/drop,
  archived unsubscribe, and `GatewayMessenger` platform-level send/upload.
- `crates/sqlite/tests/kanban_worktree.rs`: fake-git worktree anchoring/branch
  reuse/persistence/refusals and clean-vs-dirty/unpushed/shared cleanup policy.
- `crates/gateway/tests/kanban_supervision.rs`: fake-clock live claim extension, crash
  grace/recycled-PID reap + breaker, max-runtime termination/auto-block, and respawn guard
  auth/recent-success/active-PR decisions.
- `crates/tools/tests/kanban_goal_gate.rs` adds a loopback fake auxiliary server proving
  the default production judge wiring, request prompt/model/max_tokens/evidence capture,
  reject/allow transitions, and JSON/legacy parsing edge cases.
- `crates/cli/tests/kanban_cli.rs`: explicit opt-in refusal, fake-clock tick
  claim/spawn/reclaim, a real dispatched worker editing a file and completing its card
  against a loopback model, unknown-assignee failure, scratch scope refusal, bounded fake-clock daemon passes and iteration validation.

## Known gaps / intentional deviations

- **Goal continuation loop**: the production goal judge now gates handoffs, but the full
  Ralph-style `run_kanban_goal_loop` continuation/finalize/budget/quality-gate loop and the
  upstream goal quality-gate command runner are not ported; the session `GoalManager`
  controller lives in `crates/runtime/src/goal.rs` (see
  `docs/parity/GOALS_TOOL_COERCION_PARITY.md`).
- **Notifier wake paths** (`notify+wake`/`wake`, synthetic self-post, session-key
  replay, active delegations), multiplex/profile routing authorization, multi-board
  enumeration/route dedupe, locale catalog formatting, review-reason redaction/path
  scrubbing, warning-notification splitting, and media-policy prefiltering are not
  ported. `GatewayMessenger::upload_artifact` uses `Platform::send_media` (no
  thread metadata or image batch path); notification sends chunk via markdown
  chunking and merge thread metadata. Notifier event formatting is a deterministic
  subset (not the upstream i18n catalog), and task title lookup uses the configured
  board.
- **Dispatcher supervision gaps**: crash classification from worker exit trailers,
  protocol-violation streaks, tmux teardown, worker log rotation, lifecycle hook firing,
  memory-pressure concurrency caps, profile allowlist preflight, auto-decompose loop,
  review-lane forced `sdlc-review` skill and per-board corrupt-DB quarantine remain
  unported. PID fingerprints are only captured on Linux (`/proc/<pid>/stat` starttime;
  other platforms fall back to PID liveness without recycle detection), the production
  probe uses external `kill`/`tasklist` commands, and rate-limited runs can only be
  guarded once a runner records the `rate_limited` outcome. The gateway dispatcher runs
  one tick for the default board per interval; CLI tick runs one explicitly named board.
  `max_in_progress` is used as a `max_spawn` fallback.
- **Worktree workspaces**: board `default_workdir` metadata is not stored in the port's
  board schema, so a no-`workspace_path` worktree task is refused with the upstream
  guidance and callers must pass an absolute repo/path; shared-workspace scans only
  inspect the same board DB (no sibling-board scan), cleanup uses explicit git checks
  rather than a TOCTOU-hardened directory handle walk, and LSP client release / Windows
  cwd-retreat retry are omitted. Prose-discovered artifacts
  (`_merge_completion_prose_artifacts`) are not extracted; only declared
  `metadata["artifacts"]` paths are staged. Staged artifact copies use capped chunked
  copies; symlink targets resolving outside scratch are treated as non-scratch paths
  (not copied).
- **Worker runner** launches a detached subprocess (`chat -q`) and records its pid;
  it does not speak the upstream worker admission/handshake protocol, goal
  continuation loop, remote profile env overlay, secret scrubbing, or restart-safe
  cgroup scope. Approvals follow the assignee's `approvals.single_query_mode`: with the
  default (deny), file writes and terminal commands are refused, so an unattended worker
  needs that set to `approve`. Subagents delegated by a worker in a scratch workspace get no
  file or terminal tools, because the scratch exception applies only to the worker itself.
- **Gateway opt-in defaults**: upstream config defaults `dispatch_in_gateway` and
  `notify_in_gateway` to true; this bounded port leaves the new watcher loops off
  unless explicitly enabled via config or env to avoid changing existing gateway
  behavior. The schema/defaults files still carry upstream keys, and `kanban.tick`
  reads CLI flags rather than profile config.
