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

## Follow-up extension: detached drain worker, managed-store script bootstrap, ticker roster/stale yield, archive/pin refinements

- **Detached cron delivery-drain worker** (`crates/cli/src/cron_worker.rs`,
  `crates/cli/src/cron_scheduler.rs`, `crates/gateway/src/cron_ticker.rs`,
  `crates/cli/src/main.rs`):
  - `hermes cron drain-worker --root <profile>` is an internal hidden, bounded, queue-only drain
    process. It opens the profile's configured live platform bridge and pending handoff rows
    through the existing queue/recovery path without evaluating due jobs or touching ticker
    markers. ESTOP skips the pass, and the no-queue existence gate avoids creating
    `cron/deliveries.db`.
  - `spawn_detached_drain` launches the current binary detached (own process group on POSIX,
    `DETACHED_PROCESS` on Windows), appends stderr to `<profile>/logs/cron-drain-worker.log` and
    reaps the child on a background waiter thread. Its queue claims record the worker pid and
    process start time, so a worker that dies mid-send is fenced `unknown` without replay by the
    next drain (existing dead-owner fencing); pending rows continue to deliver through the live
    sender bridge.
  - `cron_ticker::TickerHooks` carries an injectable `DrainSpawner` and `StaleCodeGate`;
    `spawn_profiles_with_hooks` wires them while `spawn_profiles` keeps the previous in-process
    drain defaults. The queue-watch dispatch spawns the detached worker for a changed profile
    root under the same ESTOP/drain/lock guards; a spawn failure logs a warning and falls back to
    the in-process queue-only drain. `hermes gateway run` wires the real spawner and profile gate.
- **Managed-store POSIX script bootstrap / env isolation** (`crates/cli/src/cron_script.rs`):
  - A managed-store install (PM `facts.json` `packages.python.entry` -> `<store>/<entry>/bin/python3`)
    runs Python cron scripts on the selected dependency venv interpreter through upstream's
    `_POSIX_SCRIPT_BOOTSTRAP` `-c` bootstrap (preserves `sys.argv`, real `__main__` module,
    `sys.path[0]`, `PYTHONSAFEPATH`; live checkout stays first). `HERMES_INSTALL_STATE_DIR` (when
    absolute) or `<dependency_root>/installs/<sha256(repo)[:16]>` selects the committed
    `packages.venv.environment`, validated under `<state>/environments` with `pyvenv.cfg`; without
    a committed record the legacy `venv`/`.venv` base layout is selected. A managed store whose
    dependency interpreter is missing fails explicitly instead of falling back to an ABI-mismatched
    interpreter.
  - The managed invocation overlays `HERMES_DISABLE_LAZY_INSTALLS=1` and strips inherited
    `PYTHONPATH`, `PYTHONHOME` and `VIRTUAL_ENV` from the script process tree, matching upstream's
    no-PYTHONPATH isolation. Explicit job interpreters and operator `HERMES_MANAGED_PYTHON` /
    `HERMES_PYTHON` overrides still take precedence and receive no managed-store overlay.
- **Ticker roster, published `served_profiles`, stale-code yield, desktop fallback seam**
  (`crates/gateway/src/cron_ticker.rs`, `crates/gateway/src/continuity.rs`,
  `crates/gateway/src/serve.rs`, `crates/gateway/src/code_skew.rs`,
  `crates/cli/src/cron_scheduler.rs`, `crates/cli/src/cron_status.rs`):
  - `enumerate_profile_homes` now lives in the shared gateway ticker module (the CLI keeps a thin
    wrapper). Gateway startup publishes `served_profiles`, `pid`, `hermes_home`, `code_sha` and
    `gateway_state` in `gateway_runtime.json`; `LifecycleTracker` preserves/republishes the roster.
    `profile_gate_allows_served` combines the profile's own `gateway.pid` gate with the live
    default gateway's published roster (rejecting dead PIDs and start-time reuse).
  - `code_skew` snapshots the checkout revision at boot by reading `.git` metadata directly
    (loose refs, packed-refs and worktree gitdir/commondir; no git process) and detects drift.
    `stale_code_yield_for_profile` yields only when this process's boot fingerprint differs from
    disk, another live gateway whose published roster covers the profile reports the disk
    `code_sha`, and its `last_heartbeat`/`updated_at` is fresh (120s TTL); probe failures fail
    open. The ticker hook records `CronTickYielded: ... (stale code: booted on ..., disk is at ...)`
    plus a heartbeat/error marker and agent.log line without ticking; the scheduler `tick` path
    applies the same gate, and `hermes cron status` parses the marker into the stale-code warning.
  - Desktop dashboard ticker fallback seam: `desktop_ticker_homes`, `desktop_ticker_gate` and
    `spawn_desktop_ticker_fallback` expose a bounded, gated multi-profile fallback loop over the
    local roster with the same `TickerHooks` injectable drain/stale seams.
- **Monitor / context_from archive and model pin refinements**
  (`crates/cli/src/cron_output.rs`, `crates/cli/src/cron_monitor.rs`,
  `crates/cli/src/cron_scheduler.rs`, `crates/config/src/cron_pin.rs`,
  `crates/cli/src/cron_edit.rs`, `crates/tools/src/cronjob_manage.rs`):
  - Run archive writing normalizes CRLF/CR to LF before framing/counting; `archive_answer`,
    silent-audit header detection, archive reads and monitor snapshot reads normalize text-mode
    newlines so Windows-created documents remain readable and newline-safe.
  - A failed `monitor_state` job-record update now logs the upstream warning and continues the
    changed run instead of aborting it.
  - `hermes_config::cron_pin::main_model_pin` is shared by `cron edit --pin` and the `cronjob`
    tool: it resolves profile config with secret refs, maps custom provider display names/bare
    `custom` endpoints back to their durable `custom:<key>` identity (by provider, endpoint or
    model) and keeps `(None, None)` when no model is configured.

## Tests

- New deterministic coverage:
  - `crates/config/src/cron_pin.rs`: plain pin, missing model, keyed custom display-name
    healing, bare custom endpoint match and legacy unkeyed custom identity.
  - `crates/gateway/src/code_skew.rs`: loose refs, packed refs, unresolved ref, worktree gitdir
    metadata, skew label shortening and fail-open missing trees.
  - `crates/gateway/src/cron_ticker.rs`: published-roster gate (foreign live/dead/own record and
    roster omission), fresh-holder disk-sha/heartbeat/roster checks, stale-yield label parsing,
    stale-gate hook yielding one profile without ticking the sibling, and detached drain spawner
    dispatch/fallback under ESTOP/lock guards; `continuity.rs`: roster publication round-trip and
    tracker snapshot fields.
  - `crates/cli/src/cron_script.rs`: managed-store POSIX bootstrap argv/overlay, committed venv
    selection, named state dir override, missing-interpreter error, and command environment
    isolation.
  - `crates/cli/src/cron_output.rs`: CRLF archive read/write normalization and CRLF silent-audit
    detection.
  - `crates/cli/src/cron_worker.rs`: detached worker command args, queue drain with dead-owner
    fencing and no due-job tick, ESTOP skip; `crates/cli/tests/cron_daemon.rs`: hidden
    `cron drain-worker` CLI processes pending rows and fences dead owners.
  - `crates/cli/src/cron_scheduler.rs`: desktop ticker fallback roster/seam ticks local profiles
    and own-home fallback when enumeration is empty; standalone daemon queue-watch drain helper
    (`drain_daemon_queue_watch`) drains handoff rows on queue/WAL movement between real-clock ticks
    without re-evaluating due jobs, and `daemon_queue_watch_drains_changed_queue_without_ticking_due_jobs`
    covers it deterministically.

## Remaining gaps / parity notes

- `logs_cmd::append` writes `agent.log`; the WARNING+ `errors.log` sink (fixed 2 MiB, 2 backups)
  is written alongside it and gateway `logging::append` feeds WARNING+ gateway records into the
  same sink. Cron scheduler/monitor/output log calls stamp records with the injected `--now`
  clock (local time), while chat/CLI turn logs keep wall-clock time as they have no fake clock.
- Warning-suppression policy is applied to cron failure/diagnostic delivery only; the
  broader gateway runtime diagnostics gates (`warning_notifications.py` across chat,
  CLI and API surfaces) are not ported.
- `profiles_run_elsewhere` markers are polled live by the gateway ticker roster, the per-profile
  gate, the CLI daemon tick and the desktop ticker seam, and `hermes gateway run` refuses a marked
  launch profile (exit 78). The broader host refusal surfaces (chat/ACP/TUI, dashboard 409s,
  env-file/secret-scope reads, Kanban dispatch, MCP/hook command starts, and profile listing
  annotations) and the mark/clear plugin API are not wired. There is still no hot-serve or
  profile-reservation set beyond the published `served_profiles` roster, and the Desktop dashboard
  ticker remains a tested seam only (no separate dashboard backend command invokes it in this
  port). The in-process duplicate-spawn guard keys loops by state root/profile root rather than
  every served home.
- The detached worker only drains the durable delivery queue (queue-watch requests and explicit
  `cron drain-worker`); scheduled daemon/tick passes still drain inline, and agent/script job
  execution remains in-process (no restart-safe external job worker, external-handoff adoption or
  progress heartbeat). Ledger retry rows now surface as structured `TickReport::delivery_retries`
  and a retry success books open (`detected`/`alerted`) failure incidents `alerted` without
  resurrecting `resolved`/`closed` rows; the incident id is rebuilt from the failed execution's
  `(job_id, error_signature)` rather than stored on the ledger row. Ledger retry failure rows
  still log text lines alongside the structured outcome.
- Managed-store script bootstrap covers POSIX installs; the Windows managed-store PYTHONPATH/site
  overlay is not added (the existing Windows uv-venv bootstrap and user interpreter handling
  remain). Full secret-scope hydration beyond profile dotenv + config key-name overlay remains a
  gap.

## Follow-up extension: profile run-elsewhere markers, log clock/errors sink parity, structured ledger retries

Upstream sources re-read for this extension: `hermes_cli/profiles_run_elsewhere.py`,
`cron/scheduler_tick.py`, `cron/scheduler_provider.py`, `hermes_cli/web_server.py`
(`_start_desktop_cron_ticker`), `gateway/run_bootstrap.py`, `hermes_logging.py` and
`tests/hermes_cli/test_profiles_run_elsewhere.py`.

- **Run-elsewhere marker polling** (`crates/config/src/profiles_run_elsewhere.rs`,
  `crates/gateway/src/cron_ticker.rs`, `crates/cli/src/cron_scheduler.rs`,
  `crates/cli/src/main.rs`):
  - Markers live at `<hermes root>/profiles_run_elsewhere/<profile>.json`; any readable or
    malformed marker file marks the profile (its JSON only names the owning plugin/`since`), a
    permission-denied marker folder refuses nothing (backend-running-elsewhere semantics), and any
    other folder read error fails closed for every profile under that root. A marker covers a home
    through its written and canonicalized path and through a marker for another profile name whose
    home resolves to the same directory. `mark_profile_run_elsewhere` /
    `clear_profile_run_elsewhere` enforce canonical profile ids, non-empty plugin names and
    single-plugin ownership.
  - `enumerate_profile_homes`, `existing_profile_homes`, `profile_gate_allows_served` and the CLI
    `desktop_ticker_homes` fallback poll the markers on every cycle, so a newly marked profile is
    dropped from the served roster and stood down by the tick gate without a restart, and marking
    the fallback's own home removes the single-store fallback. `cron_scheduler::tick` returns
    before the stale-code gate/lock/due scan with a skip line for a marked profile, and
    `hermes gateway run` refuses a marked launch profile with exit code 78 after printing the
    marker's explanatory message.
  - Tests: marker round-trip/ownership/clear, invalid ids and plugin names, malformed marker
    still marks, temp/foreign names ignored, symlinked alias home, file-in-place-of-folder fails
    closed, roster filtering; ticker marker polling excludes/gates a marked profile and folds
    the folder error; CLI desktop fallback/tick skip test.
- **Deterministic log clock and gateway errors.log sink**
  (`crates/cli/src/logs_cmd.rs`, `crates/cli/src/cron_log.rs`,
  `crates/cli/src/cron_scheduler.rs`, `crates/cli/src/cron_tick.rs`,
  `crates/cli/src/cron_monitor.rs`, `crates/cli/src/cron_output.rs`,
  `crates/gateway/src/logging.rs`):
  - `logs_cmd::append_at` takes an injected `DateTime<Local>`; `append` keeps wall-clock behavior
    for chat/CLI turns. `cron_log::log_at` / `log_at_iso` thread the scheduler's fake `--now` clock
    through daemon/tick scheduler passes, monitor checks, `context_from` archive reads, stale-code
    warnings and invalid env warnings, so both `agent.log` and WARNING+ `errors.log` records carry
    deterministic timestamps in fake-clock runs.
  - Gateway `logging::append` now mirrors WARNING/ERROR/CRITICAL records from gateway-owned
    loggers into the fixed 2 MiB / 2-backup `errors.log` sink (same redacted line) in addition to
    `gateway.log`; the primary write still succeeds if the errors sink fails. Tests cover both
    log compilations' fixed rotation limits and the deterministic timestamp flow.
- **Structured ledger retry rows and incident alerting**
  (`crates/cli/src/cron_scheduler.rs`, `crates/cli/src/cron_incidents_cmd.rs`,
  `crates/sqlite/src/cron_incidents.rs`):
  - `TickReport::delivery_retries` carries one `DeliveryRetryOutcome` per drained ledger retry
    (`obligation_id`, `execution_id`, `job_id`, `delivered`, `outcome`, `incident_id`,
    `incident_alerted`) and `run_daemon` aggregates them alongside the existing text lines.
  - When a retried ledger delivery succeeds for an earlier failed execution, the scheduler rebuilds
    that run's incident id from `(job_id, error_signature)` and calls
    `alert_open_incident_at`, moving `detected` -> `alerted` and refreshing `alerted_at` on an
    existing `alerted` row while leaving operator-`closed` and job-`resolved` incidents untouched.
    The structured row reports the incident id and whether it was booked alerted.
  - Tests: sqlite lifecycle covers open-only alerting (detected/alerted refresh, resolved/closed/
    missing no-op); scheduler tests cover structured success rows, a detected incident booked
    alerted on retry success with fake-clock `alerted_at`, and a resolved incident staying
    resolved.

## Follow-up extension: cron store health, monitoring snapshot metrics and execution events

Upstream sources re-read for this extension: `cron/store_health.py`, `cron/occurrences.py`,
`agent/monitoring/{cron_health,memory_health}.py`, `gateway/memory_status.py`, and
`tests/monitoring/{test_cron_health_export,test_memory_health_export}.py`.

- **Cron store health/degraded tracking** (`crates/runtime/src/cron_store_health.rs`):
  `CronStoreHealth` mirrors upstream `_degraded`/`_recovered` records (entry/recovery
  transitions, preserved outage start, call sites, distinct `(job_id, next_run_at)` skipped keys,
  outage windows, forget-stores, probe interval throttle), `probe_store` stages a same-sized
  temporary payload beside `jobs.json`/its symlink target and checks `jobs.json`/`.tick.lock`
  writability across platforms with std-only I/O, and `probe_report`/`report_fields` expose the
  cross-process status/doctor contract. `cron_list::write_jobs` and the `cronjob` tool
  `save_store` record write failures/recovery into the process registry.
  `hermes cron doctor` reports an unwritable store (via injectable `doctor_with_store_probe`)
  and `hermes cron status` prints the probe warning + fix hint. Remaining gap: the CLI due scan
  does not yet consult `dispatch_blocked` before dispatch or record due-job skip keys on failed
  dispatch writes, and `recheck_idle`/transition listener wiring in the tick loop remains open.
- **Cron health metrics + execution telemetry** (`crates/runtime/src/monitoring/cron_health.rs`,
  `crates/gateway/src/monitoring.rs`): full upstream gauge vocabulary
  (`hermes.cron.scheduler.{heartbeat_age_seconds,last_success_age_seconds,catch_up_occurrences}`,
  `hermes.cron.jobs.{enabled,running,overdue}`, `hermes.cron.store.{writable,skipped_runs}`)
  with injectable readers and per-group fail-open; gateway `ProfileCronHealthReader` sources
  ticker markers, `cron/catch_up_occurrences`, `jobs.json`, the executions ledger and degraded
  stores. `emit_execution_state` flushes terminal lifecycle events synchronously and the CLI
  scheduler emits claimed/running/terminal/missed durable execution events onto the monitoring
  plane. `hermes.cron.store.writable` reports 0 while any process-local tracked store is
  degraded and `skipped_runs` sums recorded skip keys.
- **Logging** (`crates/cli/src/logs_cmd.rs`, `crates/runtime/src/monitoring/health.rs`,
  `crates/gateway/src/logging.rs`): `logs_cmd::append` now also appends WARNING/ERROR/CRITICAL
  records to the upstream-style `errors.log` sink (2 MiB, 2 backups, same format/redaction,
  best-effort). Gateway-owned warning+ log records are bridged into content-free
  `gateway_diagnostic` monitoring events (`gateway_log_event` / `emit_gateway_log_event`
  allowlist/classification/canonical logger name) and diagnostic OTLP log records carry the
  source logger scope/timestamp/severity number.
- **Memory health gauges and periodic OTLP export**:
  `crates/runtime/src/monitoring/memory_health.rs` ports previous-exit classification, pressure
  thresholds, heartbeat/sentinel file reads and the 1 s sampler memo; gateway snapshots append
  memory + background gauges and `/api/status` + `/health/detailed` expose the advisory `memory`
  block. `PeriodicExportState`/`PeriodicExporter` + gateway `PeriodicWorker` drive metric
  (`export_interval_seconds`, min 5 s) and diagnostics snapshot
  (`logs_export_interval_seconds`, min 5 s) ticks with bounded shutdown. OTLP/HTTP JSON adds
  per-signal resources/scopes, event timestamps, severity numbers, log scope grouping, bounded
  batch splitting (512) and defense-in-depth per-string redaction. See
  `docs/parity/AGENT_OBSERVABILITY_PARITY.md` for details/tests/gaps (install-id persistence,
  live background counts and SDK protobuf/gzip/retry details remain open).

## Follow-up extension: profiles_run_elsewhere refusal surfaces, env/secret withholding and plugin marker API

Upstream sources re-read for this extension: `hermes_cli/profiles_run_elsewhere.py`,
`hermes_cli/env_loader.py`, `agent/secret_scope.py`, `hermes_cli/config_show.py`,
`hermes_cli/status.py`, `hermes_cli/hooks.py`, `agent/shell_hooks.py`,
`hermes_cli/mcp_config.py`, `tools/context.py`, `hermes_cli/kanban_db_dispatch.py`,
`hermes_cli/send_cmd.py`, `hermes_cli/_secrets_common.py`, `cli.py`,
`gateway/run_inbound_hooks.py`, `tui_gateway/server.py` and
`tests/hermes_cli/test_{profiles_run_elsewhere,marked_home_env_values,marked_home_host_commands,marked_home_quick_commands}.py`.

- **Marker API completeness and annotations** (`crates/config/src/profiles_run_elsewhere.rs`,
  `crates/cli/src/profile_cmd.rs`, `crates/gateway/src/api_server/dashboard/profiles_admin.rs`,
  `crates/cli/src/status_cmd.rs`, `crates/cli/src/config_cmd.rs`):
  - `RunElsewhere::backend_note`, `keys_note_for_home`, `require_home_runs_here`,
    `state_root_for_home`, `profile_exists_here` and `profile_runs_elsewhere` join the marker
    helpers. Unknown profile names stay `false` for `profile_runs_elsewhere` so callers keep their
    missing-profile handling.
  - `hermes profile list` appends `[runs elsewhere]` and `hermes profile show` prints the marker
    message; dashboard `GET /api/profiles` rows include `runs_elsewhere`,
    `runs_elsewhere_plugin` and `runs_elsewhere_note`. `hermes status` and `hermes config show`
    print the upstream `.env`-keys note.
- **Env-file and secret-scope withholding**
  (`crates/config/src/credentials.rs`, `crates/config/src/secret_scope.rs`,
  `crates/config/src/secret_sources/mod.rs`, `crates/config/src/redaction.rs`,
  `crates/cli/src/config_cmd.rs`, `crates/cli/src/doctor_cmd.rs`):
  - `ProfileEnv::load` / `load_profile_only` treat a marked home's `.env` and `.op.env` as absent
    without opening them; the project `.env`, process environment and managed `.env` layers still
    apply with upstream precedence. Writers (`set_env_value`/`remove_env_value`) still write the
    home's `.env`.
  - `hydrate_with_registry` / `run_sources` skip all configured `secrets:` sources for a marked
    home and revoke any earlier applied snapshot; `resolve_external_reference` refuses with the
    marker message; `ProfileSecretScope` ignores the home's dotenv and applied external values
    while keeping the administrator-managed overlay; `RedactionPolicy::for_profile_cached`
    bypasses its cache for a marked home so its `.env` cannot set the redaction policy.
  - Direct `.env` value readers in `config_cmd`/`doctor_cmd` return no value for a marked home.
- **Host command-start refusals**
  (`crates/cli/src/main.rs`, `crates/cli/src/acp_cmd.rs`, `crates/cli/src/secrets_cmd.rs`,
  `crates/cli/src/mcp_cmd.rs`, `crates/cli/src/cron_script.rs`,
  `crates/tools/src/plugins/shell_hooks.rs`, `crates/tools/src/mcp/{config,client,manage}.rs`,
  `crates/tools/src/skills_preprocessing.rs`, `crates/rpc/src/server.rs`,
  `crates/gateway/src/kanban_dispatch.rs`, `crates/gateway/src/serve.rs`,
  `crates/cli/src/kanban_cmd.rs`):
  - `chat`, `send` and the ACP server path (after informational `--version`/`--check`/`--setup`)
    print the refusal and exit 1 before banners, discovery or credential reads; `secrets` source
    verbs and `secrets sync` refuse before starting helper binaries. `hermes gateway run` keeps
    its exit 78 refusal.
  - `ShellHookHooks::invoke` checks the marker at every event and `run_once_in` refuses before
    spawning; `hooks test` / `hooks doctor` use it. MCP config loading returns no servers for a
    marked home, `parse_entry_config`/`probe_configured_server` and `McpClient::connect` refuse
    before any stdio/HTTP transport, and `mcp add/test/configure/install/login/reauth` refuse
    before prompts, token changes or saves. `cron_script::run_script` refuses before resolving or
    starting a script; inline skill shell snippets render the refusal instead of spawning; RPC
    `command.dispatch` refuses `exec` quick commands while keeping aliases.
  - Kanban dispatch skips cards assigned to a marked profile (`skipped_run_elsewhere`), including
    a marked `default_assignee`, when `DispatchSettings::profile_root` is set (CLI tick/daemon and
    the gateway watcher); `LocalCommandWorkerRunner` refuses as a final guard.
- **Plugin marker API** (`crates/tools/src/plugins/host.rs`,
  `crates/tools/src/plugins/worker_entry.py`, `crates/tools/src/plugins/mod.rs`):
  - Host request methods `mark_profile_run_elsewhere` / `clear_profile_run_elsewhere` derive the
    state root from the plugin host's profile home, delegate to the config marker functions and
    map validation/ownership errors to plugin `ValueError`s. The external Python worker exposes
    `ctx.mark_profile_run_elsewhere(profile)` and `ctx.clear_profile_run_elsewhere(profile)`.

## Tests

- New deterministic coverage:
  - `crates/config/src/profiles_run_elsewhere.rs`: backend/keys notes, require/keys helpers,
    `profile_exists_here`/`profile_runs_elsewhere` and unreadable-folder fail-closed behavior.
  - `crates/config/src/credentials.rs`, `secret_scope.rs`, `secret_sources/mod.rs`,
    `redaction.rs`: marked-home withholding of `.env`/`.op.env`, process-env fallback, writer
    independence, scope/applied-source revocation with an injectable counting command runner, and
    redaction policy cache bypass.
  - `crates/cli/tests/profiles_run_elsewhere.rs`: chat/send/acp/secrets refusals and ACP version
    flag, config/status notes and profile list/show annotations, hooks/MCP refusal without
    starting commands or changing config.
  - `crates/cli/src/cron_script.rs`, `crates/tools/src/skills_preprocessing.rs`,
    `crates/tools/tests/mcp_client.rs`, `crates/tools/tests/plugins_facades.rs`,
    `crates/rpc/tests/tui_completion_config.rs`, `crates/gateway/tests/kanban_runtime.rs`:
    marked-profile script capture refusal, inline-shell runner-not-called refusal, MCP connect
    refusal with no transport, plugin host ctx mark/clear round-trip and validation, quick-command
    exec error with alias preserved, and Kanban marked-assignee skip with an unmarked sibling.

## Remaining gaps / parity notes

- Still not wired for `profiles_run_elsewhere`: deferred dashboard/TUI agent builds and MCP
  discovery before construction, `hermes gateway ensure` runtime discovery, web-app/profile
  access gates beyond the existing dashboard 409 scope, `.container-mode` startup handoff,
  profile-dotenv bootstrap of command sources for `secrets resolve` references, speech/vault/
  browser/key-command executable starts, and quick commands started by non-RPC gateway/CLI
  surfaces (the RPC/TUI backend path is gated).
- Cron store health tracking still does not consult `dispatch_blocked` before the CLI due scan
  dispatch or record due-job skip keys on failed dispatch writes; `recheck_idle` and the store
  transition listener are not wired into the tick loop. Detached workers remain queue-only
  (no external job execution/handoff adoption/progress heartbeat), ledger retry failure rows
  still log text alongside `TickReport::delivery_retries`, and the broader warning-suppression
  runtime diagnostics gates, Windows managed-store PYTHONPATH/site overlay, secret-scope
  template hydration beyond profile dotenv + config key-name overlay, hot-serve/profile
  reservation set and desktop ticker backend command remain open as described above.
