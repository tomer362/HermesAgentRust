# Cron daemon delivery, incident alerting and agent.log parity

Follow-up depth over the opt-in cron scheduler daemon / gateway cron ticker
(`docs/cron-scheduler.md`), pinned to upstream `403e2102`. Upstream sources:
`cron/incidents.py`, `cron/scheduler.py` (`_upsert_incident_for_failure`,
`_repeat_alert_withheld`, `_mark_incident_alerted`, `_compose_run_delivery`,
`_deliver_result`, `drain_delivery_queue`), `cron/delivery_queue.py`,
`cron/scheduler_prompt.py`, `gateway/warning_notifications.py`,
`gateway/display_config.py`, `gateway/run_delivery_queue_watch.py`,
`cron/scheduler_provider.py` and `hermes_logging.py`.

## Implemented in this extension

- **Failure incident alert delivery** (`crates/sqlite/src/cron_incidents.rs`,
  `crates/cli/src/cron_incidents_cmd.rs`, `crates/cli/src/cron_scheduler.rs`):
  - Scheduler incident transitions and cooldown comparisons share the scheduler's
    injected `--now` clock via timestamped store methods (`upsert_incident_at`,
    `set_incident_state_at`, `close_incidents_for_recovered_job_at`); the plain
    wrappers keep the existing real-clock behavior for `cron run` / `cron tick`.
  - `cron.failure_repeat_alert_hours` (default 6, from profile `config.yaml`) controls
    the reminder cooldown; `<= 0` restores per-run alerts, a missing/unparseable
    `alerted_at` delivers (legacy rows), and an operator `closed` ack always wins.
  - A failure notice only marks the incident `alerted` after it actually leaves the
    process: disposition `delivered` or `not_configured` (upstream
    `_mark_incident_alerted`). Transport failures, local/silent suppression, warning
    suppression and withheld repeats leave it `detected` so a later run can alert.
  - Withheld failures (`closed` or inside the cooldown) record delivery outcome
    `suppressed_acked` instead of plain `suppressed`.
  - Durable queue handoff carries `_failure_incident_id` in the job snapshot; the
    gateway/daemon drain marks the incident `alerted` only when the queued failure
    send settles `delivered`.
- **Warning-notification suppression policy**
  (`crates/gateway/src/warning_notifications.rs`, `cron_scheduler.rs`):
  `display.suppress_warning_notifications` with per-platform
  `display.platforms.<platform>.suppress_warning_notifications` overrides gates
  automatic failure notices per target at both the inline send and the queue-drain
  send (drain-time config changes settle an already-queued failure row `suppressed`
  without touching the transport). Only explicit booleans / boolean strings opt out;
  null, malformed blocks and unknown values inherit the lower layer. Requested
  results are never gated; a partially muted target list still delivers to the
  allowed targets.
- **agent.log logging** (`crates/cli/src/cron_log.rs` plus call sites):
  - Scheduler daemon and gateway ticker runs append `cron.scheduler` INFO/ERROR lines
    for job start, completion/failure/cancellation, output archive location, silent
    script/agent gates, delivery failures and `cron.delivery_queue` drain outcomes.
  - `cron.monitor` logs source failures, unchanged-output suppression and snapshot
    read/persist warnings; `context_from` logs invalid job ids and unreadable archives
    (`cron.scheduler`).
  - Invalid stored `reasoning_effort` pins log the upstream warning and fall back to
    config resolution; valid pins log their selection.
  - Prompt-only `hermes cron run` / `hermes cron tick` paths also append start and
    outcome records so `hermes logs --component cron` sees every cron run path.
  - Records go through the existing `logs_cmd::append` writer: upstream timestamp/level
    format, secret redaction and `logging.max_size_mb` / `logging.backup_count`
    rotation. Logging is best-effort and never fails a run.
- **Gateway cron ticker wiring/dedup** (`crates/gateway/src/cron_ticker.rs`):
  - In-process per-profile dedup skips a duplicate `spawn` for a profile whose ticker
    loop is already active (released on loop exit or handle abort); the OS profile lock
    still serializes passes across processes and with the standalone daemon.
  - Lock contention skips and tick errors append `cron.scheduler` records to
    `logs/agent.log` (errors redacted) alongside the existing heartbeat/error markers.

## Follow-up extension: multi-profile ticker, queue-only drain, archive retention, script timeout

- **Multi-profile gateway ticker** (`crates/gateway/src/cron_ticker.rs`,
  `crates/cli/src/cron_scheduler.rs`, `crates/cli/src/main.rs`):
  - `spawn_profiles` re-enumerates profile homes every cycle (live enumerator), filters
    homes that no longer exist on disk so a deleted profile is never resurrected, and
    deduplicates repeated homes. `hermes gateway run` enumerates `default` plus every
    named profile with an identity marker under the state root and appends the selected
    `--profile` launch home when it lives outside that roster.
  - Each profile is gated by `profile_gate_allows`: another live gateway process's
    `gateway.pid` stands the profile down (no tick, no heartbeat); this process's own
    record, missing/junk records and probe failures fail open. Gated/deleted profiles
    keep no markers.
  - Each profile has its own tick lock/ESTOP/drain checks, heartbeat/success/error
    markers and `agent.log`; one profile's tick failure or panic does not cancel healthy
    siblings. `cron status` on a profile reads its own markers.
  - Cadence matches upstream `InProcessCronScheduler`: deadline scheduling with
    overrun re-baseline, exponential fd-exhaustion (`EMFILE`/`ENFILE`) backoff capped at
    15 minutes (`backoff_wait_seconds`), and a housekeeping queue watch across every
    served profile that triggers **queue-only** drains (`CronTick::drain`) for changed
    roots without re-anchoring the scheduled tick deadline.
- **Queue-only handoff drain** (`crates/cli/src/cron_scheduler.rs`):
  - New `drain_delivery_handoff` opens no store when `cron/deliveries.db` does not
    exist (upstream `drain_delivery_queue` existence gate) and otherwise drains pending
    handoff rows through the same live sender bridge/ledger without evaluating due jobs
    or touching ticker markers. Dead-owner fencing now also logs
    `WARNING cron.delivery_queue` to `agent.log`; ledger retry outcomes log at
    `cron.scheduler` INFO/WARNING.
  - `GatewayTicker::drain` wires the queue-only drain into the gateway ticker's
    housekeeping watch for each profile.
- **Archive capture / retention and monitor snapshots**
  (`crates/cli/src/cron_output.rs`, `crates/cli/src/cron_scheduler.rs`):
  - Run archives honor `cron.output_retention` (default 50, non-positive disables
    pruning) instead of a fixed count, while non-`.md` files such as
    `monitor_last_output.txt` are always preserved across rotation. Run documents stay
    length-framed and `context_from` still reads newest-mtime usable archives.
- **Script timeout overlay** (`crates/cli/src/cron_scheduler.rs`,
  `crates/cli/src/main.rs`): `--script-timeout-seconds` > profile/process
  `HERMES_CRON_SCRIPT_TIMEOUT` > `cron.script_timeout_seconds` > 3600s, matching
  upstream `_get_script_timeout`; malformed env values log a warning and fall through.
- **Parallel worker resolution**: `cron.max_parallel_jobs` accepts numeric YAML strings
  as well as numbers (upstream `int(...)`), and an invalid `HERMES_CRON_MAX_PARALLEL`
  also records a `cron.scheduler` warning in `agent.log`.

## Tests

- `crates/cli/src/cron_incidents_cmd.rs`: fake-clock cooldown boundary, reminder and
  `alerted_at` re-stamp, `failure_repeat_alert_hours: 0`, legacy `alerted` row with no
  timestamp, recovery/re-open, operator ack, `mark_incident_alerted` best-effort/no
  resurrection.
- `crates/cli/src/cron_scheduler.rs`: fake-platform/fake-clock incident alert marking
  and cooldown reminder, failed-alert transport retry (incident stays `detected` until a
  delivered ping), warning-policy suppression with per-platform override and mixed
  allowed/muted targets, queued failure handoff marking `alerted` only on delivered send
  and settling suppressed (incident stays `detected`) under drain-time warning suppression.
- `crates/cli/src/cron_monitor.rs`: unchanged/failure log lines and a deterministic
  loopback `monitor_url` fetch with `security.allow_private_urls: true`.
- `crates/cli/src/cron_output.rs`: invalid `context_from` id warning in `agent.log`.
- `crates/gateway/src/warning_notifications.rs`: config parsing, malformed values,
  global/platform precedence.
- `crates/gateway/src/cron_ticker.rs`: duplicate-spawn skip and release after stop,
  failing-tick `agent.log` record (alongside existing deadline/heartbeat/ESTOP tests).
- `crates/cli/tests/cron_daemon.rs`: fake-clock daemon writes scheduler, monitor and
  redacted failure lines to `logs/agent.log`; `crates/cli/tests/cron_tick.rs` and
  `cron_incidents.rs` cover tick/`cron run` log lines; config `cron.output_retention`
  prunes run archives while preserving `monitor_last_output.txt`.
- `crates/gateway/src/cron_ticker.rs`: fd-exhaustion backoff, profile home filtering and
  own-vs-foreign gateway ownership gate, multi-profile queue watch, multi-profile tick
  with failure isolation/gating/deleted-profile skip, and queue-only drain pass marker
  isolation/ESTOP/lock behavior.
- `crates/cli/src/cron_scheduler.rs`: script timeout env/config precedence,
  profile-home enumeration (identity markers + launch home), queue-only handoff drain
  without ticking due jobs, string `max_parallel_jobs`, and queue-drain writeback.
- `crates/cli/src/cron_output.rs`: configurable retention, non-positive retention and
  monitor snapshot preservation.

## Remaining gaps / parity notes

- `logs_cmd::append` writes `agent.log` only; the separate upstream `errors.log`
  WARNING+ sink for cron records is not wired in this port, and log timestamps use
  wall-clock time rather than the fake `--now` clock (message content is deterministic).
- Warning-suppression policy is applied to cron failure/diagnostic delivery only; the
  broader gateway runtime diagnostics gates (`warning_notifications.py` across chat,
  CLI and API surfaces) are not ported.
- The gateway ticker ticks every local profile server-side, but the port has no
  Desktop-owned dashboard ticker fallback and no hot-serve/profile-reservation set:
  enumeration is a live directory read each cycle and the ownership gate only probes a
  profile's own `gateway.pid` (no published multiplexer `served_profiles` roster). The
  in-process duplicate-spawn guard keys multiplex loops by state root and single-profile
  loops by profile root, not by every served home.
- Queue-only handoff drain is still in-process (no detached gateway drain process);
  ledger retry rows remain text-only and a later retry success still does not re-mark a
  failure incident alerted.
