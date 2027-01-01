# Kanban dispatcher, notifier, goal gate, artifacts and scratch workspace — parity notes

Branches: initial `feat/kanban-dispatcher-judge`, depth-2 follow-up
`feat/kanban-dispatch-depth2`. Upstream pinned at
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
- Depth-2 tests: `crates/sqlite/tests/kanban_worktree.rs` adds board default-workdir
  persistence/inheritance/anchor refusals, prose artifact staging, symlink-escape rejection,
  and sibling-board shared/unknown cleanup deferral; `crates/gateway/tests/kanban_runtime.rs`
  adds wake modes/session keys/checkpoints/failure rewind, multiplex route authorization and
  multi-store dedupe, review-reason redaction, media policy prefilter, prose/tool artifact
  uploads and image-batch/wake bridge paths; `crates/gateway/tests/kanban_supervision.rs`
  adds exit-trailer classification, protocol violation streak breaker, rate-limit requeue,
  terminal-provider breaker, log rotation, memory pressure/derived cap, host `max_in_progress`,
  dispatch-profile allowlist and review-lane `sdlc-review` injection.

## Depth-2 follow-up (`feat/kanban-dispatch-depth2`)

### Notifier delivery depth (`crates/gateway/kanban_notify.rs`, `crates/tools/messaging.rs`)

- Delivery modes now honor `notify`, `notify+wake` and `wake`: passive pings are skipped for
  wake-only and non-push+xwake subscriptions, already-delivered pings honor the durable
  `last_ping_event_id` checkpoint, and a durable wake failure rewinds the claim without
  resending pings.
- `PlatformMessenger` gained defaulted `wake_session`, `supports_push` and `upload_artifacts`
  seams (`KanbanWakeRequest` carries platform/chat/thread, session key, task/board/profile,
  chat type, user ids, scope and parent chat anchors, wake text and diagnostic category).
  `GatewayMessenger::upload_artifacts` batches image artifacts through one
  `Platform::send_multiple_images` call and uploads other files individually.
  `GatewayMessenger::wake_session` is a bounded fallback that sends the synthetic wake text
  through the chat route because no in-process gateway session-admission handle is wired to the
  bridge yet.
- Multiplex/profile routing authorization (`subscription_authorized`): active-platform gate,
  `profile_routes` match with guild/chat/thread/parent/user anchors and hosted-thread parent
  handling, cross-profile route refusal, served-profile check and independent per-profile
  platform adapters; unauthorized subscriptions are skipped without claiming.
- Multi-board notifier ticks (`notifier_tick_multi`) enumerate stores/boards and dedupe by
  resolved database path; task titles/session/result resolve board-agnostically via
  `task_for_notify` even when the configured board differs.
- Review reasons and reviewer/implementer provenance are redacted and local filesystem paths
  are scrubbed to `[local path]` with bounded truncation. Diagnostic events are classified and
  split into diagnostic vs normal wakes when warning notifications are suppressed for the
  platform; suppressed diagnostic pings are skipped and counted.
- Artifact delivery discovers bare local file paths in completion prose and task results
  (deduped against staged artifact basenames), prefilters through `MediaPolicy::validate` when
  configured, and reports uploaded/failed/skipped-media counts.

### Workspace depth (`crates/sqlite/kanban_workspace.rs`, `crates/sqlite/kanban.rs`)

- Board `default_workdir` persists on the `boards` table (`set_board_default_workdir`,
  `board_default_workdir`, `Board.default_workdir`), is inherited only by `dir`/`worktree`
  task creation, and anchors worktree tasks that omit `workspace_path`; relative or
  non-repo defaults are refused with explicit errors.
- Shared-workspace cleanup scans sibling board databases under
  `<home>/kanban/boards/*/kanban.db` plus `<home>/kanban.db`; a live sibling task defers with
  reason `shared`, and an unreadable/corrupt sibling database defers with reason `unknown`.
- Completion prose artifacts are extracted from summary/result paths under the managed scratch
  workspace and merged into `metadata["artifacts"]` before staging. Symlink targets inside
  scratch that resolve outside scratch are rejected instead of leaking the external path.
  Scratch directory removal walks entries without following symlinks and bounds depth.

### Dispatcher supervision depth (`crates/gateway/kanban_supervision.rs`, `kanban_dispatch.rs`)

- Worker exit trailers (`[kanban-worker-exit] rc=<code>`) are parsed from the worker log and
  classified: `rc=0` while running is a protocol violation with a violation-only streak budget
  (three, rate-limited runs neutral, metadata `protocol_violation` marker persisted), `75` is
  a rate-limited requeue without counting a failure, `78` is a terminal provider failure that
  trips the breaker immediately, other codes are crashes.
- Worker logs rotate at a configurable size (`rotate_worker_log`, default 2 MiB, one backup)
  before each worker open; `LocalCommandWorkerRunner::with_log_rotation` exposes the seam.
- Memory-aware scheduling: `max_in_progress` is a host-level cap counting running tasks on
  every board; `memory_guard` derives the default cap from `/proc/meminfo` (`clamp(total/512MiB,
  2, 8)`) and defers all spawns under critical pressure or limits to one spawn under elevated
  pressure, with a deterministic `MemorySample` override for tests and injectable clock/tick.
- `kanban.dispatch_profiles` allowlist preflight skips non-listed assignees (present empty or
  malformed value fails closed and claims nothing). Review-lane claims force `sdlc-review` into
  the in-memory task skills plus worker prompt and `HERMES_KANBAN_SKILLS` env.
- Gateway dispatcher ticks every enumerated board row per interval; notifier ticks process all
  boards in the profile store.

## Known gaps / intentional deviations

- **Goal continuation loop**: the production goal judge now gates handoffs, but the full
  Ralph-style `run_kanban_goal_loop` continuation/finalize/budget/quality-gate loop and the
  upstream goal quality-gate command runner are not ported; the session `GoalManager`
  controller lives in `crates/runtime/src/goal.rs` (see
  `docs/parity/GOALS_TOOL_COERCION_PARITY.md`).
- **Notifier remaining gaps**: locale/i18n catalog formatting, active-delegation
  persistence/notice replay, and true in-process gateway session admission (push wakes and
  non-push self-posts currently go through the injectable `wake_session` seam;
  `GatewayMessenger` falls back to sending synthetic wake text through the chat route).
  Delivery-time route recheck after claim, anchorless-thread one-time warning logs, and
  full `extract_local_files` code-span masking are not ported. `upload_artifact` still uses
  per-file `Platform::send_media` with merged thread metadata; only image batches use
  `send_multiple_images`. Task title lookup is board-agnostic in this port's single store.
- **Dispatcher supervision remaining gaps**: tmux teardown, lifecycle observer hook firing
  (`on_kanban_worker_spawned`/`exited`/`stale_claim`/`dispatch_tick`), auto-decompose loop,
  per-board corrupt-DB quarantine, and forced `sdlc-review` loading inside the worker runtime
  (the skill is injected into the handoff task/prompt/env but the CLI worker does not yet
  preload skill bodies). The worker CLI does not yet write the exit trailer to its own log;
  tests inject trailers and the reader/classifier is ready once the CLI emits them. PID
  fingerprints are only captured on Linux (`/proc/<pid>/stat` starttime; other platforms
  fall back to PID liveness without recycle detection), the production probe uses external
  `kill`/`tasklist` commands, and CLI tick runs one explicitly named board while the gateway
  dispatcher ticks every board row in one profile store. Memory-pressure sampling is Linux
  `/proc/meminfo`; other hosts report unknown/no derived cap.
- **Worktree workspaces remaining gaps**: board metadata is stored in the SQLite `boards`
  row rather than a `board.json` file and has no display/archive metadata fields;
  cleanup is no-symlink-traversal and explicit-git-check based rather than a TOCTOU-hardened
  directory-handle walk, and LSP client release / Windows cwd-retreat retry are omitted.
  Prose artifact discovery is a bounded prefix scan (not a full path grammar) and only
  applies to managed scratch workspaces; staged copies use capped chunked copies. Symlink
  artifacts inside scratch that resolve outside are refused.
- **Worker runner** launches a detached subprocess (`chat -q`) and records its pid; it now
  rotates worker logs, but still does not speak the upstream worker admission/handshake
  protocol, goal continuation loop, remote profile env overlay, secret scrubbing, or
  restart-safe cgroup scope, and does not preload forced skill bodies or emit the exit
  trailer from the worker CLI. Approvals follow the assignee's `approvals.single_query_mode`:
  with the default (deny), file writes and terminal commands are refused, so an unattended
  worker needs that set to `approve`. Subagents delegated by a worker in a scratch workspace
  get no file or terminal tools, because the scratch exception applies only to the worker
  itself.
- **Gateway opt-in defaults**: upstream config defaults `dispatch_in_gateway` and
  `notify_in_gateway` to true; this bounded port leaves the new watcher loops off
  unless explicitly enabled via config or env to avoid changing existing gateway
  behavior. The schema/defaults files still carry upstream keys, and `kanban.tick`
  reads CLI flags rather than profile config.
