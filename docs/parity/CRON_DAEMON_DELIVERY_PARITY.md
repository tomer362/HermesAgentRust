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
  `cron_incidents.rs` cover tick/`cron run` log lines.

## Remaining gaps / parity notes

- `logs_cmd::append` writes `agent.log` only; the separate upstream `errors.log`
  WARNING+ sink for cron records is not wired in this port, and log timestamps use
  wall-clock time rather than the fake `--now` clock (message content is deterministic).
- Warning-suppression policy is applied to cron failure/diagnostic delivery only; the
  broader gateway runtime diagnostics gates (`warning_notifications.py` across chat,
  CLI and API surfaces) are not ported.
- Queue handoff remains an in-process enqueue/claim/send (pending rows from an external
  worker or crashed process drain on the next pass); there is no detached worker
  process. Ledger retry success still carries text only and does not re-mark an incident
  alerted after a later retry.
- The gateway ticker still covers the selected profile only (no cross-profile
  multiplex enumeration or Desktop-vs-gateway owner probe beyond the shared profile
  lock).
