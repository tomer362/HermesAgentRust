# Cron scheduler daemon (explicit opt-in)

`hermes cron daemon` is the bounded loop layer over a profile's `cron/jobs.json`. It is ported
from the pinned upstream `cron/scheduler*.py`, `cron/jobs.py`, `cron/executions.py`,
`cron/missed_runs.py`, `cron/quota_hold.py`, `cron/unreachable_retry.py`,
`cron/delivery_queue.py`, `cron/delivery_outcome.py`, `cron/monitor.py`, `cron/inbox.py` and
`gateway/delivery.py` / `gateway/delivery_ledger.py` contracts at `403e2102`.

Activation is never implicit. The command requires both explicit opt-in flags
(`--enable-scheduler-daemon --confirm-python-scheduler-stopped`), a finite `--max-iterations`
bound, and a per-profile OS lock (`cron/.scheduler-daemon.lock`). The existing one-shot
`hermes cron tick` and `hermes cron run` remain prompt-only and unchanged.

```sh
# One bounded fake-clock pass (no sleep; useful for deterministic cutover tests)
hermes cron daemon --enable-scheduler-daemon --confirm-python-scheduler-stopped \
  --now 2030-01-01T10:00:00Z --interval-seconds 60 --max-iterations 1

# Bounded real-time passes
hermes cron daemon --enable-scheduler-daemon --confirm-python-scheduler-stopped \
  --interval-seconds 60 --max-iterations 10
```

## Implemented behavior

- **Durable claims / execution ledger**: `SqliteCronClaims` (`sessions.sqlite3`) plus the new
  `CronExecutions` ledger (`cron/executions.db`): claimed → running → completed / failed /
  cancelled / missed / unknown, owner pid/start-time fencing, terminal immutability, bounded
  terminal retention (1000 rows), missed-row booking (`missed ×N (...)`) and stale claim recovery
  (expired/future-dated claims fence the occurrence failed; stale execution rows owned by dead
  processes terminalize as `unknown`). `cron runs` also surfaces missed/unknown execution rows.
- **Due / missed / grace / catch-up**: reuses the pure `cron_planning` planners, profile
  `cron.catch_up_missed`, per-job `catch_up` and `grace_minutes`, one-shot 120s grace and
  retirement, cron-lattice validation/re-anchoring, missing `next_run_at` recovery, missed-slot
  counting capped at 1000 (`counting stopped at 1000`), skipped-slot booking with catch-up off,
  and collapsed catch-up booking (`collapsed into one catch-up run`).
- **Job kinds**: prompt-only agent jobs, pre-run scripts (`.sh`/`.bash` via bash, else Python with
  validated `interpreter`), `no_agent` script jobs (stdout delivered verbatim, empty stdout /
  `{"wakeAgent": false}` silent success, non-zero/timeout failure alert), attached skills loaded
  from profile `SKILL.md` (missing skills notice), and `enabled_toolsets` /
  `platform_toolsets.cron` with interactive `clarify`/`cronjob` toolsets removed. Workdir and
  script timeout are supported; script output is redacted and provider credential env vars are
  stripped from children.
- **Delivery**: job `deliver` (comma targets, `local`, `origin`, bare-platform home channels,
  `all`, `inbox`, explicit `platform:chat[:thread]`, `bot-chat[:profile]`) and `failure_deliver`
  resolve against profile `.env`/process env and `config.yaml` `home_channel` addresses (Telegram
  `TELEGRAM_CRON_THREAD_ID`/`*_THREAD_ID`, first-home `origin` fallback), dedup targets and fail
  closed on unknown/unsupported targets. Explicit chat-only targets on Telegram/Slack inherit the
  origin topic/thread when it is the same chat and durable (Slack home-chat per-message artifacts
  stay dropped); multiple spellings collapse to one lane. A configured profile platform adapter
  set is bridged through `GatewayMessenger::send_cron_delivery_for_job` (chunking, thread
  metadata, `job_id`/`notify` metadata honoring `cron.delivery.notify`, native media uploads) and
  the gateway `DeliveryRouter` (`deliver_cron_async`/`retry_cron_due_async`); with no configured
  platform the default refusal sender is preserved. `wrap_response` per-job/global controls the
  upstream `Cronjob Response:` header/footer (explicit config only; absent keeps the port's raw
  default). `MEDIA:<path>` directives are stripped, path-validated, redacted and delivered
  through native media hooks (per-file failures surface). `inbox` files the run session's
  `cron_inbox` marker and clears its read watermark; `bot-chat` fails closed with an explicit
  unsupported-target error.
- **Delivery queue / write-back**: `SqliteDeliveryQueue` (`cron/deliveries.db`) persists one
  idempotent `pending` row per execution id before sending, atomically claims it
  (`pending`→`delivering`) with owner pid/start-time stamps, finishes it under the owner fence as
  `delivered`/`failed`/`suppressed`, redacts terminal payloads and errors (URL credentials, query
  tokens, bearer/vendor keys), retains 1000 terminal rows and moves older ones to
  `delivery_tombstones` (a re-enqueue of a tombstoned id returns the terminal disposition without
  resending). Legacy queue schemas (missing `for_failure`, no `suppressed` CHECK) migrate on open;
  pending claims order by parsed instant across DST folds; same-process active deliveries are not
  fenced as abandoned; `enqueue_and_wait`/`terminalize_wait_timeout` leave an unclaimed row queued
  (deferral) and fence a claimed one `unknown` without replay. Dead-owner `delivering` rows are
  fenced `unknown` and never replayed; pending handoffs drain on the next daemon pass. Terminal
  queue outcomes and successful ledger retries write back to the execution (`delivery_outcome`)
  and to the current job completion (`last_status`, `last_delivery_error`, `last_delivery_queued`),
  fenced by the latest execution id and `canonical_completions`.
- **Monitor / continuity / pins**: `monitor_script` or bounded `monitor_url` sources hash exact
  output bytes and persist `monitor_state` + snapshot; unchanged suppresses the agent as a silent
  run, changed/first run injects `## Run Context` with a capped unified diff (context lines and
  hunks matching `difflib.unified_diff`) and output block, and source failure alerts without
  updating the hash. Every run archives a length-framed document under `cron/output/<job_id>/`
  (retained bounded); `context_from` (including `"self"` continuity) reads archives newest-mtime
  first and injects the newest usable non-silent answer, clipped head+tail to 8000 chars. Per-job
  `model`, `provider`, `base_url` (validated with the cronjob create/update origin policy),
  `reasoning_effort` and `wrap_response` pins beat `cron.*` and profile defaults. Prompt assembly
  carries the full cron hint (`[CRON_FAILURE]`/recursion wording), scans the user prompt strictly
  and runtime-loaded skills/script/monitor/context_from data with the looser assembled-prompt tier
  (sanitizing invisible unicode instead of permanently killing the job).
- **Bounded script environment**: `.sh`/`.bash` or Python (validated `interpreter`, then
  `HERMES_MANAGED_PYTHON`/`HERMES_PYTHON`, then profile `venv`/`.venv`/`python` Python
  candidates, then PATH default), interpreter validation checks executable bit and resolved
  symlink image (rejecting `pythonw`/shell), `HERMES_HOME` bridged, expanded provider/messaging
  credential blocklist plus profile config-declared `key_env`/credential `${VAR}` names stripped,
  and profile `terminal.env_passthrough` names overlaid from the profile dotenv scope while
  Hermes provider credentials stay refused. Windows uv venv `pythonw`/launcher overlay and the
  `site.addsitedir` bootstrap are ported; cancellations/timeouts kill the descendant tree,
  including setsid grandchildren.
- **Toolset / MCP resolution**: per-job `enabled_toolsets` (with explicit `[]` zero-toolset
  fail-closed and `no_mcp` sentinel), `platform_toolsets.cron`, composite `hermes*` aliases, and
  MCP allowlist merge: naming an MCP server by bare or `mcp-` spelling keeps a narrow allowlist
  (configured-but-disabled stays off), otherwise enabled servers join; interactive
  `messaging`/`clarify` and, unless `cron.allow_agent_scheduling` is true, `cronjob` are removed,
  and `agent.disabled_toolsets` subtracts from native and MCP toolsets.
- **Retry / quota / unreachable**: failure-text classification parks recurring jobs past a quota
  window (`quota_hold_until`, coalescing interval fires to the window end and cron fires to the
  next legal occurrence after it), runs the bounded unreachable-model/storage-busy ladders
  (`5/15/30m`, `1/5m`) with repeat-budget preservation on ladder rungs (`ladder_rung`), off-lattice
  retry-fire allowance fenced by the stored expression fingerprint, and clears markers once a run
  reaches the model. Config switch `cron.retry_unreachable` is honored (default on).
- **Cancellation / shutdown**: SIGINT/SIGTERM cancel the active token; `hermes cron cancel` stops
  live agent turns through the existing claim watcher and kills running script process groups;
  cancelled runs book `last_status=cancelled` without bumping failure streak or incidents.
- **Lifecycle guards**: ESTOP (`hermes pause`) is checked each pass and blocks dispatch; runtime
  `check_cron_lifecycle` scans prompt + script (plus referenced scripts) for gateway lifecycle
  commands, blocks self-targeting `hermes -p <current> gateway restart|stop` while allowing
  sibling-profile fleet operations, masks inert quoted heredoc documentation but still catches
  written-then-executed heredoc scripts and code-consumer bodies, and refuses unscannable
  oversized/SQLite own scripts with a named "could not scan" error; blocked jobs pause without
  side effects; daemon shutdown token is checked between passes, during sleeps, and inside
  script/model execution.
- **Parallel workers / boundedness**: due jobs execute through a bounded async worker stream
  (`--max-parallel-jobs` > `HERMES_CRON_MAX_PARALLEL` > `cron.max_parallel_jobs` [number or
  numeric string] > unbounded, always capped by `--max-jobs-per-tick` with an atomic dispatch
  budget and an in-process `(profile, job)` in-flight guard). Invalid `HERMES_CRON_MAX_PARALLEL`
  logs a `cron.scheduler` warning in `agent.log`. Results are emitted in job order regardless of
  completion order. One pass runs per tick with `--max-iterations`, script timeout resolved as
  `--script-timeout-seconds` > `HERMES_CRON_SCRIPT_TIMEOUT` > `cron.script_timeout_seconds` >
  3600s, and a profile daemon lock. Run archives honor `cron.output_retention` (default 50,
  non-positive disables pruning; `monitor_last_output.txt` is never pruned). Deterministic fake
  clock with `--now` advances by `--interval-seconds` instead of sleeping.
- **Gateway cron ticker / lifecycle guards**: `hermes gateway run` spawns
  `gateway::cron_ticker::spawn_profiles` over the same scheduler + live sender bridge, enumerating
  `default` + named profiles with identity markers plus the selected launch home every cycle,
  skipping deleted homes and profiles owned by another live gateway (`profile_gate_allows`), with
  per-profile locks/ESTOP/markers/agent.log and isolated failures. The loop schedules against
  deadlines (re-baselining after overruns), applies upstream EMFILE/ENFILE exponential backoff
  (capped at 15 minutes), writes bounded `cron/ticker_heartbeat`, `ticker_last_success` and
  `ticker_last_error` markers, and `hermes cron status` reports heartbeat/success ages, writer
  liveness and the last error. A multi-profile queue watch fires queue-only handoff drains
  (`CronTick::drain` → `drain_delivery_handoff`) for profiles whose `deliveries.db`/WAL changed
  between scheduled ticks without re-anchoring the tick deadline; the scheduled pass still drains
  and evaluates due jobs.

## Tests

- `crates/cli/tests/cron_daemon.rs`: opt-in/bounds, fake-clock bounded loop + execution ledger,
  missed/collapsed catch-up booking and `cron runs`, no-agent scripts/silence/failure alerts,
  skills + scripts + toolsets + session tool pin, runtime lifecycle guard, quota hold window,
  unreachable retry ladder repeat-budget preservation, outbound ledger refusals and
  `not_configured`, stale claim/execution fencing, daemon lock contention, live cancel of a
  running script, monitor change/unchanged gating, `context_from` injection/archiving, model pins
  + inbox filing + bot-chat fail-closed delivery + parallel worker overlap + loose prompt
  scanning; lifecycle guard unit/integration coverage (profile-aware siblings, heredocs,
  referenced/unscannable scripts).
- `crates/cli/src/cron_scheduler.rs` unit tests: silence/failure markers, failure classification,
  home-channel/`all`/inbox/bot-chat/origin target resolution, origin/topic thread inheritance,
  `wrap_response` precedence, MCP allowlist merge, parallel-worker resolution, fake-platform live
  messenger delivery with media/ledger/metadata, live retry write-back, queue handoff drain,
  dead-owner unknown fencing, tombstone fencing, media extraction and sync media hooks.
- `crates/cli/src/cron_monitor.rs` unit tests: exact hash, unchanged suppression, unified
  change diff, failure leaves state untouched and unsafe URLs fail closed.
- `crates/cli/src/cron_output.rs` unit tests: framed archive round-trip, long-prompt response
  extraction, silent fallback, head+tail clipping, traversal skip.
- `crates/cli/src/cron_script.rs` unit tests: wake gate, script path confinement, shell success
  and failure redaction, profile `env_passthrough` with provider-credential refusal and dotenv
  overlay, managed Python candidate selection, interpreter validation, Windows uv-venv/bootstrap
  argv helpers.
- `crates/gateway/src/delivery.rs` unit tests: fake-platform cron delivery obligations, dead-target
  abandonment, backoff-gated retry delivery; `messaging.rs`: live delivery bridge chunking,
  thread/job/notify metadata, media upload and fail-closed targets; `settings.rs`: config home
  channels; `cron_ticker.rs`: deadline schedule/de-overrun, heartbeat/success/error markers,
  ESTOP/drain/lock yields, failing-tick survival.
- `crates/sqlite/src/cron_executions.rs` / `delivery_queue.rs` unit tests: durable
  transitions/immutability, missed rows and delivery-outcome settlement, handoff grace/adoption,
  queue claim/finish owner fences, DST instant ordering, legacy schema migration and error
  redaction, wait-timeout deferral/unknown fencing, retention/tombstones and idempotent
  re-enqueue.
- `crates/tools/src/cronjob_manage.rs` lifecycle guard unit tests: self vs sibling profile-flag
  restarts, inert heredoc vs written-then-run/code consumers, referenced and unscannable own
  scripts.

## Known gaps / parity notes

- The standalone daemon builds configured platform adapters and calls their `send`/media paths
  directly; it does not run the gateway listener, relay/E2EE transports, cross-profile Bot Chat
  admission, mirror-to-session delivery, room targets, warning-notification suppression policy,
  or adapter reconnect-only queueing. With no configured profile platform the refusal sender
  (`outbound delivery is disabled`) still records failures in the ledger.
- Delivery queue handoff is drained in-process: each daemon/gateway pass drains pending rows, and
  the gateway multi-profile queue watch runs a queue-only `drain_delivery_handoff` between ticks
  for changed profiles (no detached worker/drain process). Ledger retries carry text only
  (attachments are not re-queued after a failed send; a later retry success does not re-mark a
  failure incident alerted), and message formatting/wrapping defaults to raw unless
  `cron.wrap_response` is explicitly configured.
- `deliver=inbox` files the run session marker only (no Desktop/Web Inbox RPC list/continuation);
  `bot-chat` targets and `all` with no configured home fail closed as recorded delivery errors /
  `not_configured`.
- Monitor URL fetches are timeout/byte/redirect bounded (identity encoding, shared SSRF check),
  but network behavior is exercised only by URL-policy unit coverage; monitor snapshots keep a
  single file outside the 50-document run archive retention; the LCS diff caps inputs at 1200
  lines.
- Quota and unreachable classification is text-based (no typed `AuthError` cause-chain check and
  no exchange-level proof that zero model/tool calls ran). `429` without quota/rate wording is not
  treated as a quota hold.
- Sparse-cron quota recovery may only fire at the next legal occurrence after the window (no
  off-lattice recovery-fire planner); there is no cadence cache.
- `cron run`/`cron tick` retain their existing prompt-only refusal behavior for monitor,
  `context_from`/continuity, model/provider/base_url/reasoning pins, scripts and non-local
  delivery; the opt-in daemon executes them.
- Skill loading covers profile `SKILL.md` lookup and missing-skill notices; bundles, slash-command
  injection/config and usage bumps are not ported.
- Script execution lacks the Python managed-store dependency-venv selection/PYTHONPATH pin used by
  PM-managed Python installs (the Rust port has no managed store), and full secret-scope
  hydration beyond the profile dotenv + config key-name overlay.
- Execution ledger lacks live external-worker handoff adoption beyond the `handoff_pending`
  adoption-grace methods and canonical receipts, live-owner wedged-claim derived sweeps, and
  progress heartbeat stamping for long agent/script runs; one-shot finite dispatch pre-claiming is
  approximated by the claim/outcome fence instead of `claim_dispatch`. Job write-back relies on
  `canonical_completions` written by scheduler runs, so a crash before `record_run` cannot rewrite
  the job record (the execution still settles).
- No detached/restart-safe worker process, canonical gateway admission or provider multiplex
  liveness; the gateway ticker enumerates and ticks every local profile with per-profile gates and
  markers, but there is no Desktop dashboard ticker fallback, no published multiplexer
  `served_profiles` ownership roster (gate is the profile's own `gateway.pid`) and no
  stale-code yield gate; dispatch stays in-process.
- `cron run` cancellation reason plumbing for job records remains generic (`cancelled`).
