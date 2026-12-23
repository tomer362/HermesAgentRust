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
  closed on unknown/unsupported targets. A configured profile platform adapter set is bridged
  through `GatewayMessenger::send_delivery` (chunking, thread metadata, native media uploads) and
  the gateway `DeliveryRouter` (`deliver_cron_async`/`retry_cron_due_async`); with no configured
  platform the default refusal sender is preserved. `MEDIA:<path>` directives are stripped,
  path-validated, redacted and delivered through native media hooks (per-file failures surface).
  `inbox` files the run session's `cron_inbox` marker and clears its read watermark; `bot-chat`
  fails closed with an explicit unsupported-target error.
- **Delivery queue / write-back**: `SqliteDeliveryQueue` (`cron/deliveries.db`) persists one
  idempotent `pending` row per execution id before sending, atomically claims it
  (`pending`→`delivering`) with owner pid/start-time stamps, finishes it under the owner fence as
  `delivered`/`failed`/`suppressed`, redacts terminal payloads, retains 1000 terminal rows and
  moves older ones to `delivery_tombstones` (a re-enqueue of a tombstoned id returns the terminal
  disposition without resending). Dead-owner `delivering` rows are fenced `unknown` and never
  replayed; pending handoffs drain on the next daemon pass. Terminal queue outcomes and successful
  ledger retries write back to the execution (`delivery_outcome`) and to the current job completion
  (`last_status`, `last_delivery_error`, `last_delivery_queued`), fenced by the latest execution id
  and `canonical_completions`.
- **Monitor / continuity / pins**: `monitor_script` or bounded `monitor_url` sources hash exact
  output bytes and persist `monitor_state` + snapshot; unchanged suppresses the agent as a silent
  run, changed/first run injects `## Run Context` with a capped diff/output block, and source
  failure alerts without updating the hash. Every run archives a length-framed document under
  `cron/output/<job_id>/` (retained bounded); `context_from` (including `"self"` continuity)
  injects the newest usable non-silent answer, clipped head+tail to 8000 chars. Per-job `model`,
  `provider`, `base_url` (validated with the cronjob create/update origin policy) and
  `reasoning_effort` pins beat `cron.model`/`cron.model_provider` and profile defaults.
- **Bounded script environment**: `.sh`/`.bash` or Python (validated `interpreter`, then
  `HERMES_MANAGED_PYTHON`/`HERMES_PYTHON`, then profile `venv`/`.venv`/`python` Python
  candidates, then PATH default), `HERMES_HOME` bridged, provider/messaging credentials stripped,
  and profile `terminal.env_passthrough` names overlaid from the profile dotenv scope while
  Hermes provider credentials stay refused.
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
  `check_cron_lifecycle` scans prompt + script (defense in depth beyond create-time validation)
  and pauses blocked jobs without side effects; daemon shutdown token is checked between passes,
  during sleeps, and inside script/model execution.
- **Boundedness**: one sequential pass per tick with `--max-jobs-per-tick`, `--max-iterations`,
  `--script-timeout-seconds`, and a profile daemon lock. Deterministic fake clock with `--now`
  advances by `--interval-seconds` instead of sleeping.

## Tests

- `crates/cli/tests/cron_daemon.rs`: opt-in/bounds, fake-clock bounded loop + execution ledger,
  missed/collapsed catch-up booking and `cron runs`, no-agent scripts/silence/failure alerts,
  skills + scripts + toolsets + session tool pin, runtime lifecycle guard, quota hold window,
  unreachable retry ladder repeat-budget preservation, outbound ledger refusals and
  `not_configured`, stale claim/execution fencing, daemon lock contention, live cancel of a
  running script, monitor change/unchanged gating, `context_from` injection/archiving, model pins
  + inbox filing + bot-chat fail-closed delivery.
- `crates/cli/src/cron_scheduler.rs` unit tests: silence/failure markers, failure classification,
  home-channel/`all`/inbox/bot-chat/origin target resolution, fake-platform live messenger
  delivery with media and ledger, live retry write-back, queue handoff drain, dead-owner unknown
  fencing, tombstone fencing, media extraction and sync media hooks.
- `crates/cli/src/cron_monitor.rs` unit tests: exact hash, unchanged suppression, change diff,
  failure leaves state untouched and unsafe URLs fail closed.
- `crates/cli/src/cron_output.rs` unit tests: framed archive round-trip, long-prompt response
  extraction, silent fallback, head+tail clipping, traversal skip.
- `crates/cli/src/cron_script.rs` unit tests: wake gate, script path confinement, shell success
  and failure redaction, profile `env_passthrough` with provider-credential refusal, managed
  Python candidate selection.
- `crates/gateway/src/delivery.rs` unit tests: fake-platform cron delivery obligations, dead-target
  abandonment, backoff-gated retry delivery; `messaging.rs`: live delivery bridge chunking,
  thread metadata, media upload and fail-closed targets; `settings.rs`: config home channels.
- `crates/sqlite/src/cron_executions.rs` / `delivery_queue.rs` unit tests: durable
  transitions/immutability, missed rows and delivery-outcome settlement, queue claim/finish owner
  fences, unknown fencing, retention/tombstones and idempotent re-enqueue.

## Known gaps / parity notes

- The standalone daemon builds configured platform adapters and calls their `send`/media paths
  directly; it does not run the gateway listener, relay/E2EE transports, cross-profile Bot Chat
  admission, mirror-to-session delivery, room targets, warning-notification suppression policy,
  or adapter reconnect-only queueing. With no configured profile platform the refusal sender
  (`outbound delivery is disabled`) still records failures in the ledger.
- Delivery queue handoff is drained in-process by the next daemon tick (no separate gateway drain
  process or in-memory active-delivery set), has no per-attempt wait timeout, and ledger retries
  carry text only (attachments are not re-queued after a failed send). Tombstone retention is
  fixed at 1000 terminal rows; there is no queue file upgrade migration from older schemas.
- `deliver=inbox` files the run session marker only (no Desktop/Web Inbox RPC list/continuation);
  `bot-chat` targets and `all` with no configured home fail closed as recorded delivery errors /
  `not_configured`.
- Monitor URL fetches are timeout/byte/redirect bounded and use the shared SSRF URL safety check,
  but network behavior is exercised only by URL-policy unit coverage; monitor snapshots keep a
  single file outside the 50-document run archive retention.
- Quota and unreachable classification is text-based (no typed `AuthError` cause-chain check and
  no exchange-level proof that zero model/tool calls ran). `429` without quota/rate wording is not
  treated as a quota hold.
- Sparse-cron quota recovery may only fire at the next legal occurrence after the window (no
  off-lattice recovery-fire planner); there is no cadence cache.
- `cron run`/`cron tick` retain their existing prompt-only refusal behavior for monitor,
  `context_from`/continuity, model/provider/base_url/reasoning pins, scripts and non-local
  delivery; the opt-in daemon executes them.
- Skill loading covers profile `SKILL.md` lookup and missing-skill notices; bundles, slash-command
  injection/config and usage bumps are not ported. Toolset resolution lacks MCP server merging
  and `no_mcp` sentinel semantics.
- Script execution lacks the managed-store dependency-venv bootstrap/PYTHONPATH rules, Windows
  `pythonw`/uv launcher handling, full secret-scope hydration beyond the profile dotenv overlay,
  and full lifecycle-guard referenced-script/cloud-path walk (the runtime guard scans prompt +
  direct script text).
- Execution ledger lacks upstream handoff adoption (`handoff_pending`), canonical receipts,
  live-owner wedged-claim derived sweeps, progress heartbeat stamping for long agent/script runs,
  and retention ordered by `finished_at`; one-shot finite dispatch pre-claiming is approximated by
  the claim/outcome fence instead of `claim_dispatch`. Job write-back relies on
  `canonical_completions` written by scheduler runs, so a crash before `record_run` cannot rewrite
  the job record (the execution still settles).
- No parallel worker pool, detached/restart-safe worker process, canonical gateway admission or
  provider multiplex liveness; passes are sequential and bounded per invocation. There is no
  gateway ticker integration, daemon heartbeat/status file, or `agent.log` logging.
- `cron run` cancellation reason plumbing for job records remains generic (`cancelled`).
