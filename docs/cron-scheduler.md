# Cron scheduler daemon (explicit opt-in)

`hermes cron daemon` is the bounded loop layer over a profile's `cron/jobs.json`. It is ported
from the pinned upstream `cron/scheduler*.py`, `cron/jobs.py`, `cron/executions.py`,
`cron/missed_runs.py`, `cron/quota_hold.py`, `cron/unreachable_retry.py`,
`cron/delivery_queue.py` (ledger-facing subset), `cron/delivery_outcome.py` (outcome fields) and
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
- **Delivery**: job `deliver` (comma targets, `local`, `origin`, platform targets) and
  `failure_deliver` are routed through `hermes-gateway`'s `DeliveryRouter::deliver_cron`, which
  writes full obligations (job id, execution-derived stable id, platform/chat/thread, content,
  attempts, backoff/dead-target state) to `SqliteDeliveryLedger`. Outcomes (`delivered`, `failed`,
  `suppressed`, `not_configured`) land on the execution and job (`last_status=delivery_failed`,
  `last_delivery_error`). Delivery failures retry on the shared backoff tiers through
  `retry_cron_due`.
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
  running script.
- `crates/cli/src/cron_scheduler.rs` unit tests: silence/failure markers, failure classification,
  target parsing, fake-platform delivery retry with ledger backoff/settlement.
- `crates/gateway/src/delivery.rs` unit tests: fake-platform cron delivery obligations, dead-target
  abandonment, backoff-gated retry delivery.
- `crates/sqlite/src/cron_executions.rs` unit tests: durable transitions/immutability, missed rows
  and delivery-outcome settlement.
- `crates/cli/src/cron_script.rs` unit tests: wake gate, script path confinement, shell success
  and failure redaction.

## Known gaps / parity notes

- No live platform adapter bridge for a standalone daemon: the CLI's default sender is the
  router's refusal policy (`outbound delivery is disabled`), which records failures in the ledger.
  Tests inject a fake platform sender; wiring real gateway adapters to cron delivery is still open.
- Delivery retry success settles the ledger row only; it does not retroactively rewrite an earlier
  run's job `last_status`/`last_delivery_error`/execution `delivery_outcome`.
- Upstream `cron/delivery_queue.py` handoff (pending/delivering/tombstones/unknown fencing,
  suppressed notification policy, per-attempt wait timeout) and `delivery_outcome.py` write-back
  are not ported; the ledger obligations are synchronous instead.
- `deliver=inbox`, `bot-chat`, `all`, platform home-channel resolution, media uploads, mirror
  delivery and Cron delivery notifications are not implemented; unknown/unsupported targets fail
  closed and are recorded in the ledger.
- Quota and unreachable classification is text-based (no typed `AuthError` cause-chain check and
  no exchange-level proof that zero model/tool calls ran). `429` without quota/rate wording is not
  treated as a quota hold.
- Sparse-cron quota recovery may only fire at the next legal occurrence after the window (no
  off-lattice recovery-fire planner); there is no cadence cache.
- Monitor jobs (`monitor_script`/`monitor_url`), `context_from` continuity/run-document archives,
  model/provider/base_url pins and `reasoning_effort` pins are refused by the daemon (not silently
  ignored). `cron run`/`cron tick` retain their existing prompt-only refusal behavior.
- Skill loading covers profile `SKILL.md` lookup and missing-skill notices; bundles, slash-command
  injection/config and usage bumps are not ported. Toolset resolution lacks MCP server merging
  and `no_mcp` sentinel semantics.
- Script execution lacks the managed-store Python bootstrap/PYTHONPATH rules, Windows launcher
  handling, `terminal.env_passthrough`/secret-scope overlay, and full lifecycle-guard
  referenced-script/cloud-path walk (the runtime guard scans prompt + direct script text).
- Execution ledger lacks upstream handoff adoption (`handoff_pending`), canonical receipts,
  live-owner wedged-claim derived sweeps, progress heartbeat stamping for long agent/script runs,
  and retention ordered by `finished_at`; one-shot finite dispatch pre-claiming is approximated by
  the claim/outcome fence instead of `claim_dispatch`.
- No parallel worker pool, detached/restart-safe worker process, canonical gateway admission or
  provider multiplex liveness; passes are sequential and bounded per invocation. There is no
  gateway ticker integration, daemon heartbeat/status file, or `agent.log` logging.
- `cron run` cancellation reason plumbing for job records remains generic (`cancelled`).
