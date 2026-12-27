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
