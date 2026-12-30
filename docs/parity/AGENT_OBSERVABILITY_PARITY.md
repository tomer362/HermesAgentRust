# Agent observability, completion notices and prompt-cache/background-review lifecycle

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/monitoring/{emitter,events,redaction,otlp_exporter,gateway_health,gateway_health_export,cron_health,memory_health,policy}.py`,
`agent/completion_notices/{rendering,awaiting}.py`, `agent/prompt_cache_clock.py`,
`agent/prompt_cache_routes.py`, `agent/prompt_cache_lifecycle/*`, `agent/background_review.py`,
`terminal_backends/process_registry.py` notification/drain paths, plus their tests and the
existing Rust `runtime`, `gateway`, `providers`, `exec`, `sqlite`, `cli` and `config` seams.

This slice is a bounded extension; existing CLI/gateway behavior is preserved, no vendor OTel SDK is
bundled, and no `unsafe` code is used. A built-in OTLP/HTTP JSON exporter now backs configured
monitoring export.

## Implemented

### Monitoring emitter, redaction and injectable OTLP/metrics seam

Modules: `crates/runtime/src/monitoring/{mod,emitter,events,redaction,otlp,health}.rs`.

- **Emitter** (`emitter.rs`): bounded `MAX_QUEUE = 10_000` ring with drop-oldest (newest wins),
  fire-and-forget `emit` that never raises into callers, `DRAIN_BATCH = 256`, daemon dispatcher,
  fail-isolated subscribers (`catch_unwind` per subscriber), deterministic condvar-based `flush`
  (no sleeps), `stats()`, `close()`, and the dormant process singleton
  (`get_emitter`/`emit`/`reset_emitter_for_tests`) enabled by the first subscriber.
- **Typed events** (`events.rs`): `GatewayHealthEvent`, `GatewayDiagnosticEvent`,
  `CronExecutionEvent`, mirroring upstream wire keys and carrying no prompts, messages, tool
  arguments/results, session history or usage analytics.
- **Redaction** (`redaction.rs`): one unconditional scrub before egress — bearer/header
  credentials, vendor key prefixes, secret-looking assignments, URL query credentials and PEM
  blocks, then PII (email, UUID, phone); `redact_bounded` caps by characters and empty values
  become `[redacted]`. Fails closed to `[redaction-unavailable]`.
- **OTLP seam** (`otlp.rs`): injectable `OtlpExporter` trait (`export_spans`, `export_metrics`,
  `export_logs`, `shutdown`), `UnavailableExporter` default, `OtlpStreamer` and
  `DiagnosticLogStreamer` subscribers, `StreamerSubscription`, allowlisted `hermes.*` span/log
  attributes, canonical resource attributes (`service.name`, hashed `service.instance.id`,
  `telemetry.scope`, allowlisted bounded resource labels), signal endpoint rewriting
  (`/v1/traces` → `/v1/metrics`/`/v1/logs`), and `headers_env` resolution read at export time
  (values never stored/logged). Config parsing mirrors `monitoring.*` defaults and intervals.
- **Health/cron projection** (`health.rs`): content-free gateway health snapshot metrics
  (`hermes.gateway.*`, `hermes.platform.*`) and events, runtime-status lifecycle/platform event
  projection, opaque `sha256:<24>` cron job keys, cron error classification with auth-word
  boundaries, `project_execution_event`, `MonitoringRuntime` start/export-once/shutdown fail-open
  lifecycle (`disabled` / `otlp_unavailable` reasons), and an injectable exporter factory seam.
- **CLI config-only monitoring status** (`crates/cli/src/monitoring_cmd.rs`) remains intact and
  deepened: it reports OTLP traces/metrics/logs signal targets, env-backed header names (never
  values), allowlisted resource attributes with a hashed `service.instance.id`, and built-in
  exporter availability; the OTel SDK line still reports the vendor SDK as not installed.

### Built-in OTLP/HTTP JSON exporter

Module: `crates/runtime/src/monitoring/otlp_http.rs` (re-exported from `runtime::monitoring`),
wired by `crates/gateway/src/monitoring.rs`.

- `OtlpHttpClient` is the injected POST-JSON transport seam; `OtlpHttpExporter` implements
  `OtlpExporter` for spans, metrics and diagnostic logs, posting OTLP/HTTP JSON
  (`resourceSpans`/`resourceMetrics`/`resourceLogs`) to the configured endpoint with
  `signal_endpoint` rewriting (`/v1/traces` → `/v1/metrics`/`/v1/logs`, other paths pass through).
  Payloads carry only the allowlisted resource attributes and already redacted signal attributes;
  `headers_env` is resolved at export time and never placed in the payload, logged or stored.
  Non-2xx responses return an error and callers stay fail-open.
- Gateway host wiring: `monitoring::start` builds the live exporter when
  `monitoring.gateway_health_export.enabled` and `monitoring.export.otlp` configure an endpoint
  (`start_with_exporter` still lets hosts/tests inject an exporter). `headers_env` resolves through
  the profile env layers then process env. The HTTP adapter runs `reqwest::blocking` on a dedicated
  OS thread so exports triggered from the async gateway runtime never block/drop a runtime, with a
  5 s timeout.

### Gateway monitoring host wiring

Module: `crates/gateway/src/monitoring.rs`, wired into `crates/gateway/src/serve.rs`.

- `monitoring::start` / `start_with_exporter` read the profile's effective `monitoring.*` config,
  build a snapshot provider over `gateway_runtime.json` (`continuity::read_runtime_status`), start
  the `MonitoringRuntime` with the process emitter, export initial metrics/snapshot events when an
  injected exporter exists, and shut down fail-open on drop. Without an injected exporter the
  runtime stays disabled (`otlp_unavailable` when configured), so gateway startup behavior is
  unchanged.

### Completion notices: rendering, lifecycle and config hooks

Modules: `crates/runtime/src/completion_notices/{mod,rendering,lifecycle}.rs`,
`crates/config/src/completion_notices.rs`, wired into `crates/exec/src/registry.rs`.

- **Rendering** (`rendering.rs`): bounded port of `completion_notices/rendering.py` for process
  completions, heartbeats (tail/join/output text/display title), watch matches/disabled/overflow,
  async delegation single/batch/failure notices, child-process attribution/suppression, wake and
  resume policies (`delegation_wakes_parent`, `completion_resumes_parent`), `ProcessNotificationBatch`,
  `group_process_notifications`, `TimelineNotification`, and compact UI display titles separate
  from the full model payload (`process_completion_display_text`,
  `async_delegation_display_text`, `heartbeat_display_text`).
- **Lifecycle** (`lifecycle.rs`): `NoticeLifecycle` queue with atomic `take_ready` owner holds
  under the queue mutex, `release`, ordered `requeue_front`, `owner_pending` /
  `awaits_notification` over running/retained/queued/in-flight states, consumed-id tracking,
  `retained_for_delivery`, and `drain_notifications` ownership routing (fail-closed panicking
  callback, foreign requeue, consumed/child filtering).
- **Config hooks** (`crates/config/src/completion_notices.rs`): `NotificationMode`
  (`off`/`concise`/`all`, boolean compatibility, unknown → `concise`),
  `CompletionNoticeConfig` reading `display.background_process_notifications`,
  `delegation.surface_child_process_notifications` and `terminal.process_wait_auto_notify` from
  raw YAML or merged JSON, with methods for turn driving, delivery promises, auto-promote gating
  and child-notice surfacing (`async_delegation` results still land when process wakes are off).
- **Process registry** (`crates/exec/src/registry.rs`): `SpawnOptions { notify_on_complete }` and
  `spawn_with_options`; a notifying process publishes one redacted completion event on exit,
  `wait`/`read_log`/`kill` mark completions consumed while `poll` stays read-only, and
  `drain_notifications` / `drain_notifications_owned` apply the lifecycle, renderer and registry
  redactor. Existing `spawn`/`spawn_with_pty` behavior is unchanged (notify defaults off).
  The terminal tool still reports async completion delivery as unsupported because the CLI/gateway
  turn-admission preemption loop is not ported in this slice (see gaps).

### Prompt-cache host wiring: clock/route recording and warmer timer

Modules: `crates/providers/src/prompt_cache_lifecycle/host.rs` (re-exported from
`prompt_cache_lifecycle`), SQLite methods in `crates/sqlite/src/lib.rs`, host wiring in
`crates/cli/src/{main,interactive}.rs` and `crates/gateway/src/api_server/mod.rs`.

- **Host seam** (`PromptCacheHost`): injectable `ClockStore` (`MemoryClockStore`), injectable
  `WarmerScheduler` (`ManualScheduler` for deterministic tests, `ThreadScheduler` for hosts),
  injectable `WarmReplay` transport, and a `RequestTrace` handle attached to the model. On each
  response it folds attempt facts into `CacheClock::record` / `record_cache_response`, feeds the
  learned route store (`store_path` or `routes::default_path`), persists the event JSON through
  `ClockStore`, arms `PromptCacheWarmer`, and schedules/cancels the timer. Timer firing runs
  `warmer.fire` with the replay seam, persists clock updates and reschedules (or stops fail-open
  when no replay transport exists). `cancel`, `end_turn`, `claim_edge`, `reset_session`,
  `snapshot`, `window`, `record_attempt`, `start_in_flight`, `record_payload_response` cover the
  host lifecycle. `PromptCacheTrackingSession` wraps any `Session` to observe main-loop
  `record_usage` (auxiliary calls untouched). `pricing_rates` derives bundled per-million pricing
  from the existing pricing table; `host_warm_config` fills standard config fields.
- **SQLite**: `SqliteSession::prompt_cache_clock`, `set_prompt_cache_clock` and
  `prompt_cache_generation` (compaction count) round-trip the session's stored clock event.
- **CLI wiring** (`main.rs`, `interactive.rs`): both interactive and one-shot chat load the stored
  clock/generation before the turn, attach the host trace to the model, fold usage through
  `PromptCacheTrackingSession`, and persist the latest event to the session row. Existing
  `run_one_turn` became generic over `Session` (no behavior change). Session resets drop the host
  trace until a new host is built.
- **Gateway API server wiring** (`api_server/mod.rs`): `prepare_gateway_turn` seeds the clock store
  from the session, builds the host with the profile route store path, attaches the trace during
  model construction, folds each `ClientHistory::record_usage` into the host and persists the
  clock event on the session. Review/streamed/buffered turns all share the same path.

### Background-review lifecycle hooks and failure isolation

Module: `crates/gateway/src/background_review.rs`.

- Added `ReviewLifecycleEvent` (`Scheduled`, `Skipped`, `Started`, `Summary`, `Completed`,
  `Failed`), with `kind()` and JSON `to_value()`, and injectable `ReviewHooks` (blanket impl for
  closures, `NoopReviewHooks`, `Reviewer::{with_hooks,set_hooks}`). `after_turn` emits `Skipped`
  when a due review is dropped because one is already running; the task emits `Scheduled`/
  `Started` and then `Summary` (when there are writes), `Completed`, or `Failed`.
- **Failure isolation**: every hook call runs under `catch_unwind` so a panicking sink can never
  fail a review or the live turn; the async `run_review` future is also wrapped in
  `AssertUnwindSafe(...).catch_unwind()` so an abrupt panic inside the task emits `Failed` and
  releases the per-session slot instead of escaping. Existing stderr summary/error lines are
  preserved.

## Deterministic tests

All added tests are deterministic/injectable: manual scheduler + explicit `now` for prompt-cache
timers, condvar flush for the emitter, injectable exporter recorders for OTLP/metrics, fake
`ExecBackend` for process completion, and a loopback-free failing-route test for review hooks. No
new test relies on wall-clock sleeps for correctness.

- `crates/runtime/src/monitoring/{redaction,events,emitter,otlp,health}.rs`: secret/PII/fail-closed
  redaction; event shapes; emitter disable/drop-oldest/panic isolation/unsubscribe; config/header
  resolution/resource allowlist/span + diagnostic log streamers/failing exporter; health snapshot
  metrics + redaction; cron projection/error classification; fail-open runtime start/shutdown and
  status transition events.
- `crates/runtime/src/completion_notices/{rendering,lifecycle}.rs`: display titles, full process/
  heartbeat/watch/async delegation rendering, batching/grouping, wake/resume policies, atomic
  owner holds, requeue continuity, fail-closed ownership and consumed/child filters.
- `crates/config/src/completion_notices.rs`: mode parsing/compatibility, defaults, child-surface and
  auto-notify hooks.
- `crates/exec/src/registry.rs` notification tests: redaction/format/drain filters, fake-backend
  notify-on-complete single completion, wait consumption, silent spawn no-notice.
- `crates/providers/src/prompt_cache_lifecycle/host.rs`: pricing derivation, clock/route/store
  recording, manual timer firing with capped replay, restore validation (session/generation/route),
  no-replay fail-open stop, explicit attempt/in-flight seams.
- `crates/sqlite/tests/prompt_cache_clock.rs`: clock event round-trip/reopen/clear and generation
  tracking compactions.
- `crates/gateway/src/monitoring.rs`: disabled fail-open profile, enabled profile with injected
  exporter, baseline snapshot without runtime status, status transition helper, and loopback
  OTLP/HTTP test proving configured metrics + traces POST to `/v1/metrics` and `/v1/traces` with
  profile-resolved headers and no secret/install-id leakage to the body.
- `crates/runtime/src/monitoring/otlp_http.rs`: fake-client tests for per-signal URLs, resolved
  headers at export time, OTLP JSON payload shapes/attributes, non-2xx error reporting, empty
  batches not hitting the network, and disabled/endpointless config building no exporter.
- `crates/gateway/src/background_review.rs`: skipped hook event, panicking hook isolation, failing
  review emits Scheduled/Started/Failed and releases the slot.

## Parity notes and documented gaps

- **No vendor OTel SDK / transport gaps**: `monitoring.status` still reports the vendor SDK as not
  installed; the built-in OTLP/HTTP JSON exporter covers configured gateway export, while the OTel
  Python SDK wire details (protobuf, gzip, retry/backoff, trace id generation algorithm) are not
  replicated. `MonitoringRuntime` exports an initial metrics snapshot only; periodic metric/log
  export loops (`PeriodicExportingMetricReader`, snapshot timer, warning/error log handler bridge)
  are not ported. `memory_health` gauges and full gateway diagnostic event emitters are not wired
  into the gateway lifecycle beyond status transitions/snapshot.
- **Monitoring config/wiring**: `headers_env` values resolve from the profile env layers and
  process env at export time (profile env wins); install-id `ensure_install_id` persistence is not
  ported (an empty id hashes as `unknown`); health snapshot metric field ordering/values follow
  upstream where ported, but host memory-pressure/previous-exit gauges are absent. Because
  `signal_endpoint` matches upstream's pass-through behavior, a bare collector base URL without a
  `/v1/traces` or `/v1/metrics` suffix is posted unchanged for every signal.
- **Completion notices**: model-not-found delegation notices, auto-resume notices, live transcript
  attribution registry, durable delegation delivery claim/ack ledger and host notification park
  backoff are not ported. The process registry and renderer/lifecycle are ready, and watch
  patterns, heartbeats, persist_on_release and `processes.json` recovery are now ported in the
  registry (see `docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`), but CLI/gateway turn
  admission/drain loops are still not wired so terminal `notify_on_complete` results keep the
  existing explicit "async unsupported" envelope while consumers can drain queued notices via
  `SpawnOptions`/`Registry::drain_notifications`.
- **Prompt-cache host**: real hosts wire clock/route recording, SQLite persistence and timer
  scheduling, but no replay transport is injected yet, so a live keep-alive timer fails open with
  `cache warming replay transport unavailable in this host` rather than sending a capped replay.
  `start_in_flight` is available on the host seam but not called from the turn loop. Per-turn
  gateway hosts are rebuilt per request (idle persistent warming across requests needs a
  per-session host cache); interactive `/new`/resume drops host tracing until a new host is built.
  Learned-route writes default to the profile route store path; upstream's MoA aggregator route
  override and `max_input_tokens`/input-budget interactions remain separate.
- **Background review**: hooks are a new in-process seam; no plugin/monitoring subscriber is
  attached by default (NoopHooks) and API-server review summaries still log only. `turn_waits_for_
  background_work` / plugin-fork cancellation and upstream's `review.summary` TUI event are not
  ported in this slice.

## Follow-up extension: health gauges, periodic OTLP export and log sinks (depth 2)

Upstream sources re-read for this extension: `agent/monitoring/{cron_health,memory_health,
gateway_health_export,otlp_exporter}.py`, `gateway/{memory_status,status,shutdown_watchdog,
lifecycle_ledger}.py`, `hermes_logging.py`, `cron/store_health.py`, and
`tests/monitoring/{test_cron_health_export,test_memory_health_export,test_gateway_health_export,
test_otlp_exporter}.py`.

### Cron health snapshot and execution lifecycle emission

Module: `crates/runtime/src/monitoring/cron_health.rs` (re-exported from `runtime::monitoring`).

- Injectable `CronHealthReader` + `build_cron_health_snapshot` port the full upstream metric
  vocabulary with per-group panic/error fail-open: `hermes.cron.scheduler.heartbeat_age_seconds`
  and `last_success_age_seconds` (omitted when no marker exists), `catch_up_occurrences`,
  `jobs.enabled`, `jobs.running`, `jobs.overdue`, `store.writable` and `store.skipped_runs`.
  Overdue detection matches `_is_overdue` / `_compute_grace_seconds`: half schedule cadence
  clamped to 120 s..2 h for interval/cron schedules, explicit `grace_minutes` floored at 120 s,
  tolerant 0..=1440 normalization, and naive timestamps inheriting the scheduler offset.
- `project_execution_event` is complemented by `emit_execution_state` /
  `emit_execution_state_with`: events go through the injected emitter and terminal statuses
  (`completed`/`failed`/`unknown`/`cancelled`/`missed`) flush synchronously with a bounded 1 s
  wait, matching upstream `cron_health.emit_execution_state`. The CLI scheduler now emits for
  durable execution create/running/terminal and missed-occurrence rows.
- Gateway host wiring (`crates/gateway/src/monitoring.rs`): `ProfileCronHealthReader` reads
  ticker markers (`cron_ticker`), `cron/catch_up_occurrences`, `cron/jobs.json`, the durable
  executions ledger (`inflight()`) and process-local degraded-store records; the composed snapshot
  appends cron gauges with upstream's empty attribute maps.

### Memory health gauges and `/api/status` / `/health/detailed` probes

Module: `crates/runtime/src/monitoring/memory_health.rs` (re-exported from `runtime::monitoring`).

- `MemoryHealthStatus` / `collect_memory_status` port `gateway/memory_status.py`: reads
  `<home>/state/gateway.heartbeat` (RSS/swap/MemTotal/MemAvailable in MB, 150 s freshness TTL)
  and `<home>/state/gateway.lifecycle.json` (prior unclean/OOM/watchdog/memory-starved flags and
  opaque `boot_id`), never raising on missing/corrupt files.
- `classify_pressure` uses the upstream absolute (64/128 MiB) and fractional (5%/15%) thresholds;
  `previous_exit_class` preserves worst-first precedence
  (`oom_kill_cgroup` > `watchdog_memory_starved` > `watchdog` > `oom_kill_host` > `suspected_oom`
  > `unclean` > `none` > `unknown`). `build_memory_health_metrics` emits
  `hermes.gateway.previous_exit` and `hermes.gateway.memory_pressure` with value 1 and the
  bounded label attribute carrying the gateway snapshot's base resource attributes.
- `MemoryHealthSampler` memoizes the file read for 1 s of injectable monotonic time (upstream
  `_status_memo`); `collect_now` is the production convenience. The gateway snapshot provider
  appends these gauges, and the dashboard `/api/status` + API-server `/health/detailed` responses
  include the advisory `memory` block (coarse MB/enums/booleans only, not folded into readiness
  `overall`, matching upstream `_advisory_pressure`).
- Snapshot composition: `extend_gateway_health_snapshot` / `HealthSnapshotExtras` append
  `hermes.gateway.background_work`, `hermes.gateway.background_delegations`, memory gauges and
  cron gauges in upstream order with shared base attributes, and `OBSERVABLE_METRIC_NAMES` lists
  every registered gauge (regression-tested).

### Periodic OTLP/metrics export, payload depth and redaction

Modules: `crates/runtime/src/monitoring/{health,otlp,otlp_http}.rs`, wired in
`crates/gateway/src/monitoring.rs`.

- `PeriodicExportState` implements the deterministic metric (`export_interval_seconds`, min 5 s)
  and diagnostics-snapshot (`logs_export_interval_seconds`, min 5 s) deadlines with explicit
  `now` seconds, re-baselining overruns and no sleeps. `MonitoringRuntime::tick_periodic` and
  `PeriodicExporter` run due exports via the injected exporter/emitter/provider; panicking
  providers/exporters stay fail-open. `MonitoringGuard` owns a bounded background
  `PeriodicWorker` (condvar wait, 2 s bounded shutdown) for the gateway host.
- OTLP/HTTP JSON payload depth (`otlp_http.rs`): per-signal resources
  (`telemetry.scope` `gateway_monitoring`/`gateway_health`/`gateway_diagnostics`) and scopes
  (`hermes.monitoring` / `hermes.gateway.health` / per-source-logger or
  `hermes.gateway.diagnostics`), event timestamps for spans/logs, `severityText` +
  `severityNumber` (DEBUG=5, INFO=9, WARN=13, ERROR=17, FATAL=21), zero trace/span ids + flags
  for log records, scope grouping for logs, and bounded batch splitting
  (`DEFAULT_MAX_BATCH_SIZE = 512`, configurable via `with_batch_size`). Every exported string
  passes a defense-in-depth fail-closed redaction pass in addition to signal mapping redaction.
- Warning/error log bridge: `gateway_log_event` / `emit_gateway_log_event` project
  gateway-owned WARNING/ERROR/CRITICAL log records into content-free `gateway_diagnostic`
  events (canonical `hermes_agent.` prefix stripping, bounded error classification, source logger
  allowlist); `crates/gateway/src/logging.rs` calls it for every gateway log line. The diagnostic
  log streamer carries the validated source logger as the OTLP instrumentation scope and the
  event timestamp.
- Logging sink parity: `crates/cli/src/logs_cmd.rs::append` now also writes WARNING+ records to
  the fixed 2 MiB/2-backup `errors.log` sink (same format/redaction as `agent.log`, best-effort),
  closing the cron/CLI `errors.log` gap.

### Cron store health tracking and probes

Modules: `crates/runtime/src/cron_store_health.rs` (re-exported from `hermes_runtime`), wired in
`crates/cli/src/{cron_list,cron_doctor,cron_status}.rs` and `crates/tools/src/cronjob_manage.rs`.

- `CronStoreHealth` ports `cron/store_health.py`'s degraded/recovered records: entry/exit
  transition data, preserved outage start across recovery, call-site tracking, distinct
  `(job_id, next_run_at)` skipped-run keys, `outage_covers`, `forget_stores`, end-recovery window,
  and the cross-process `report_fields`/`notice_fields` shape (`store`, `error`, `since`, `fix`,
  optional `skipped`). `probe_store` stages a same-size temporary payload beside `jobs.json`
  (or its symlink target), checks `jobs.json`/`.tick.lock` writability and removes the temp file;
  `probe_report` exposes the status/doctor view. `note_writable` clears degraded state on a
  landed save; unwritable errno classification mirrors EPERM/EACCES/ENOSPC/EROFS/EDQUOT.
- `cron_list::write_jobs` and the `cronjob` tool `save_store` record write failures/recovery in the
  process-wide registry. `hermes cron doctor` reports an unwritable store (injectable
  `doctor_with_store_probe` seam) and `hermes cron status` prints the probe warning/fix hint.
  `build_cron_health_snapshot` exports `hermes.cron.store.writable` (0 when any tracked store is
  degraded, host-wide) and summed `hermes.cron.store.skipped_runs`.

### Deterministic tests added

- `crates/runtime/src/monitoring/cron_health.rs`: full metric vocabulary/order/values, omitted
  freshness markers, degraded store counts, per-group error/panic fail-open, overdue grace
  boundaries (interval/cron/override/disabled/naive timestamps), terminal event emission/flush
  and opaque job key.
- `crates/runtime/src/monitoring/memory_health.rs`: all previous-exit precedence labels, unknown
  without ledger, pressure tiers + stale-heartbeat unknown, malformed/OOM-scope checks, JSON
  shape, 1 s sampler memoization.
- `crates/runtime/src/monitoring/{health,otlp_http}.rs`: extended gauge vocabulary invariant,
  gateway log bridge allowlist/redaction, periodic schedule due/re-baseline/no-sleep behavior,
  interval clamping, panicking provider fail-open, OTLP per-signal resources/scopes, severity
  numbers, event timestamps, log scope grouping, batch splitting, defense-in-depth redaction.
- `crates/runtime/src/cron_store_health.rs`: degrade/recover/outage-window, carried start,
  throttled dispatch probe, forget departed stores, writable probe/temp cleanup, errno
  classification, skip-key extraction.
- `crates/gateway/src/monitoring.rs`: snapshot provider appends cron/memory/background gauges;
  loopback OTLP test updated for per-signal resource/scope names and memory/cron metrics.
- `crates/cli/src/{logs_cmd,cron_doctor}.rs`: `errors.log` WARNING+ sink and injectable
  unwritable-store doctor check.

### Remaining gaps / parity notes (depth 2)

- `ensure_install_id` persistence (minting and writing `monitoring.install_id` into config.yaml)
  is still not ported; an empty id hashes as `unknown`.
- Background work/delegation gauges are wired with an injectable host counter
  (`snapshot_provider_with_background`) and default to 0 in the gateway startup provider because
  the background subagent/process registries are created later in API-server state; host wiring
  of live counts remains open.
- OTLP wire details still differ from the vendor Python SDK: OTLP/HTTP JSON only (no protobuf or
  gzip), no exporter retry/backoff queue, deterministic hash trace/span ids instead of random SDK
  ids, and no periodic metric observable-gauge callback model (the port snapshots on explicit
  interval ticks and splits batches itself).
- `/api/status` and `/health/detailed` expose the advisory memory block, but `gateway/disk_status`
  + the readiness `disk` probe remain unported (`disk probe not ported` detail is preserved) and
  memory pressure is not folded into readiness status (matching upstream's advisory contract).
- `cron/store_health` scheduler dispatch skip uses the runtime `dispatch_blocked` seam and
  degraded/recovered metrics, but the CLI scheduler's due scan does not yet consult
  `dispatch_blocked` before dispatch or pass due-job keys into `note_unwritable`; `skipped_runs`
  is therefore 0 unless callers record skipped keys. `recheck_idle`/`probe_store` confirmation on
  idle ticks and the transition listener/notice hook are not wired into the CLI tick loop.
- Full gateway warning/error log handler attachment happens in the log writer path (sync bridge);
  logs written directly to `gateway.log` by other writers bypass it, and the Python logging
  filter/queue semantics are not replicated.

## Depth 2 extension

See `AGENT_CORE_REMAINDER_DEPTH2_PARITY.md` for prompt-cache replay transport/in-flight trace arming, completion-notice fallback rungs and auxiliary call hooks (including the depth-2 proxy sources/checkpoints/LSP slices).
