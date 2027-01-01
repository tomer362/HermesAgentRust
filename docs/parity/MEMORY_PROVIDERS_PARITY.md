# External memory providers — parity notes

Upstream reference: `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`
(read-only checkout at `/Users/rachelbernadsky/tmp/hermes-agent-upstream`).

## Upstream sources inspected

- `agent/memory_provider.py`, `agent/memory_manager.py`,
  `agent/memory_manager_tools.py`, `agent/memory_context.py`,
  `agent/agent_init_memory_provider.py`, `agent/turn_context.py`,
  `agent/background_review.py`, `agent/inline_tool_executors.py`,
  `agent/tool_executor.py`, `run_agent.py`
- `plugins/memory/{__init__,config_schema,query_rewrite}.py`
- `hermes_cli/{memory_setup,profile_memory_config,memory_provider_migration}.py`,
  `hermes_cli/subcommands/memory.py`, `hermes_cli/web_routers/memory_providers.py`,
  `hermes_cli/web_server_memory.py`, `hermes_cli/web_routers/ops.py`
- Upstream tests: `tests/agent/test_memory_provider.py`,
  `test_memory_recall_indicator.py`, `test_memory_write_bridge.py`,
  `test_memory_manager_fork_scope.py`, `test_memory_sync_redaction.py`,
  `tests/tools/test_memory_target_contract.py`,
  `tests/plugins/memory/*`, `tests/hermes_cli/test_memory_*`,
  `test_profile_memory_config.py`, `test_profiles_memory_hooks.py`,
  `test_web_memory_provider_storage.py`

## Implemented slice

### Config, profiles, migration (`crates/config/src/{memory_provider,profile_memory_config}.rs`)

- `memory.provider` selection with upstream core sentinels (`""`, `default`,
  `builtin`, `built-in`, `none`) and safe-name validation (no traversal).
- Per-provider config profiles (`memory.<provider>` maps, legacy
  `memory.provider_config` merged underneath) and `memory.prefetch_spill_enabled`.
- Declarative `config_schema.json` provider schema model (`ProviderConfigSchema`,
  `ProviderField`, field kinds `text|select|secret|bool|number|json`, options,
  `env_key`, aliases, env fallbacks, inline/group/info/scope/required/url).
- Profile plugin discovery under `<profile>/plugins/<name>` and
  `<profile>/plugins/memory/<name>`: manifest metadata, schema load errors,
  required env vars (`requires_env` + schema env keys), parking via
  `plugins.disabled`, readiness/status rows (`ready`, `needs_config`,
  `unavailable`, `missing`), and flat provider-state read (`<profile>/<name>/config.json`).
- Migration notices for providers that shipped in core (`hindsight`, `honcho`,
  `mem0`, `supermemory`, `openviking`, `retaindb`, `byterover`, `holographic`)
  and generic configured-but-not-installed providers, with catalog install
  commands (`hermes plugins install <name>`).
- Profile cloning: `--clone` carries the active provider's `<profile>/<provider>/`
  directory and/or `<provider>.json` into the clone, tightened owner-only
  (`0600` on Unix), with post-clone notice support and safe provider-name
  validation. Unreadable/malformed configs produce no notice.
- `write_env_value` profile `.env` writer with identifier validation, CR/LF/NUL
  stripping, quoting and launch-only/deny-list refusal (`LD_*`, `DYLD_*`,
  `GIT_CONFIG_*`, `HERMES_HOME`, `PYTHONPATH`, `PATH`, `HOME`, etc.).
- Profile secret-scope hydration (`crates/config/src/secret_scope.rs`): a profile's own
  `.env` + hydrated external secret-source values + managed `.env` snapshot, bound per-thread
  for lifecycle hooks with fail-closed lookup (no caller-process fallback for a missing profile
  secret).
- Profile lifecycle hooks: `ProfileLifecycleHook` seam on `Profiles` invoked after profile
  create/rename (panics swallowed); `RegistryProfileLifecycleHook` runs
  `on_profile_created`/`on_profile_renamed` for the effective provider selection (including
  `${VAR}` expansion through the new profile's own scope) with the profile secret scope bound;
  wired into CLI profile create/rename and dashboard profile create/rename. Fresh profiles with
  no external provider skip hydration/provider loading. The registry now resolves lifecycle and
  runtime providers through a profile-aware `ProviderLoader` fallback seam when no static factory
  matches.
- Parked/dependency/OAuth metadata (`crates/config/src/memory_provider.rs`):
  `parked_provider_notice`, `declared_dependency_notice`, `provider_oauth_flow_path`, and
  `ProviderStatusRow.{parked,notice}`; status rows, CLI status/setup, runtime registry errors and
  dashboard provider resolution surface parked (`plugins.disabled`) and declared-python-dependency
  guidance without running provider code.

### Provider abstraction, manager and turn hooks (`crates/tools/src/{memory_provider,memory_context,memory_turn}.rs`)

- Provider-agnostic `MemoryProvider` trait with the upstream lifecycle:
  `initialize`, `is_available`, `unavailable_reason`, `system_prompt_block`,
  `prefetch`, `queue_prefetch`, `recall_status`, `sync_turn`,
  `get_tool_schemas`, `handle_tool_call`, `shutdown`, `query_rewrite`,
  `on_turn_start`, `on_session_end`, `on_session_switch`, `on_pre_compress`
  (checkpoint API v1/v2 + `require_checkpoint`), `on_delegation`,
  `on_memory_write`, `get_config_schema`, `save_config`,
  `read_config_fields`/`write_config_fields`.
- Injectable `MemoryProviderRegistry` (name -> constructor), profile-aware `ProviderLoader`
  fallback seam, parked-provider refusal before loading, and profile manager construction with
  availability warning reason and provider initialization; hosts/tests can register deterministic
  fake providers.
- `MemoryManager`: reserved `builtin` slot plus at most one external provider;
  schema load before mutation; reserved core tool names skipped; wrapped/bare
  schema normalization; tool gate (`memory_provider_tools_enabled`) and schema
  injection helper; routing with panic isolation; prefetch/query-rewrite merge;
  deterministic recall indicator (`🧠 Provider — recalled N memories`);
  `sync_turn`/`queue_prefetch`; session boundaries and delegation; built-in
  memory tool write mirroring (add/replace/patch→replace/remove, batch
  operations, committed `previous_content` only, staged/failed writes ignored);
  egress secret scrubbing on every fan-out with inline `data:` media passthrough;
  `subagent` context suppresses writes/recall while keeping checkpoint handoff;
  reverse-order shutdown. Fan-outs are synchronous in this bounded port (no
  background worker thread / stuck-call admission gate).
- Provider-agnostic query rewrite normalization matching upstream
  `plugins/memory/query_rewrite.py` validation rules, plus an injectable
  `QueryRewriter` seam and per-provider `query_rewrite` hook.
- Memory-context fencing: `<memory-context>` wrapping with system note,
  repeated-recall bullet dedupe, pre-wrapped provider output sanitization,
  streaming scrubber and output fence scrubber.
- `MemoryTurnHooks` / `CompositeTurnHooks` drive `on_turn_start` + `prefetch`
  on `pre_llm_call` (skipping trivial prompts) and `sync_turn` +
  `queue_prefetch` on `post_llm_call`, composed with plugin-host hooks.
- **Compaction checkpoint handoff** (`crates/runtime/src/compaction/memory.rs`,
  `crates/runtime/src/lib.rs`, `crates/tools/src/dispatcher.rs`): `MemoryProvider` gained
  `on_pre_compress_checked(messages, require_checkpoint)` (default delegates to
  `on_pre_compress`; v2 providers can honor the signal/fail closed). `MemoryManager` passes
  the required signal only to v2 providers, normalizes transcript rows into raw v1 messages
  and direct user/assistant evidence for v2, and redacts/bounds provider context
  (`sanitize_memory_context`, strict URL-credential redaction, 6k cap with
  `HERMES-CONTEXT-COMPRESSION` elision marker). The runtime turn loop invokes the hook
  before an automatic summary, injects the escaped `MEMORY PROVIDER CONTEXT` JSON-string
  block into the summary request, and fails closed (`BLOCKED_MISSING_PREREQUISITE:
  required pre-compress checkpoint unavailable: ...`) when `compression.checkpoint_required`
  is armed with no capable/failing provider. Detached review forks exempt the gate like
  upstream `_persist_disabled` forks.
- **Recall spill and lifecycle edges** (`crates/tools/src/memory_spill.rs`,
  `crates/tools/src/memory_provider.rs`): oversized external prefetch results spill to
  private per-session files under `hook_outputs` (or configured directory) when
  `hooks.output_spill.enabled` and the memory opt-in ceiling permit, with the upstream
  preview header/head/tail; builtin recall never spills. `TurnStartContext` carries
  platform, message_count, tool_count, author trio and previous_message (populated by the
  runtime `pre_llm_call` payload); `MemoryTurnHooks` exposes the deterministic recall
  indicator and returns it alongside the fenced context. `commit_session_boundary` runs
  old-session extraction strictly before provider rebinding (a panicking extraction still
  switches), and `claim_teardown` gives session-end/soft-release one idempotent owner.

### Tool integration (`crates/tools/src/dispatcher.rs`)

- `Tools::with_memory_manager` exposes provider tools only with the `memory`
  toolset, routes calls to the provider manager with profile/session context,
  appends the provider `system_prompt_block` after the built-in MEMORY.md/USER.md
  blocks (gated identically to tool exposure), and mirrors successful built-in
  `memory` tool writes to external providers. Built-in store limits, threat
  scanning and approval staging are unchanged.

### CLI (`crates/cli/src/{memory_cmd,memory_host,main,interactive}.rs`)

- `hermes memory status` reports built-in settings, configured provider config
  values, plugin installed/availability state, missing env vars with URLs, the
  systemd/gateway `.env` hint, parked (`turned off`) notices, declared dependency notes,
  installed plugin list with active marker, and migration notices/install commands for missing
  providers.
- `hermes memory setup` renders declared pip-dependency guidance (Python preparation remains a
  gap) and runs declared manifest `external_dependencies` check commands through the shared
  bounded `hermes_config::memory_setup` runner, printing install hints for missing sidecars
  without executing installs.
- `hermes memory off` clears `memory.provider` (preserving comments).
- `hermes memory reset [--yes] [--target all|memory|user]` preserves the
  existing confirmation/listing behavior.
- `hermes memory setup [provider]`: provider selection picker (Enter keeps the
  active provider / built-in on fresh installs), direct provider setup with
  schema prompts (select/text/bool/number/json/secret), config persistence via
  comment-preserving edits, `.env` secret persistence, `builtin`/core sentinel
  selection, unknown-provider guidance and catalog install hints.
- Runtime wiring: CLI chat/one-shot loads the configured provider through the
  registry seam, attaches it to `Tools` before system-prompt/tool-pin
  resolution, composes memory turn hooks with plugin hooks, tracks session
  switches/reset/rewind/new/resume, runs `on_session_end` and shutdown at
  session exit, and passes the manager into the background review setup.

### Background review hooks (`crates/gateway/src/background_review.rs`)

- `ReviewSetup` accepts the external memory manager; memory review forks
  advertise provider tool schemas, allow/route provider tools with external
  effect classification, and mirror committed review memory writes through
  `notify_memory_tool_write`. Skill-only reviews keep memory tools withheld.

### Gateway turns and dashboard (`crates/gateway/src/api_server/*`)

- Gateway turns attach the profile's configured provider manager and memory turn
  hooks before prompt resolution, and pass the manager into `ReviewSetup`.
- Per-session provider manager cache (`crates/gateway/src/api_server/memory_sessions.rs`,
  bounded port of `api_server_memory_sessions.py`): one initialised `MemoryManager` per
  `(profile home, session id)` checked out exclusively before a turn and parked when the
  prepared turn drops, across `/v1/chat/completions` (buffered/streamed),
  `/api/sessions/{id}/chat[/stream]`, `/v1/responses`, `/v1/runs` and `AgentTurnRunner`.
  Bounds come from `agent.agent_cache.{max_size,idle_ttl_secs}`; entries older than the
  7-day retry horizon are not reused; displaced/idle/LRU-evicted managers are drained and
  shut down (`close_all` on gateway shutdown). Shutdown is synchronous inline.
- New dashboard routes (authenticated by the existing gate):
  `GET /api/memory` (active provider, status rows, built-in file sizes),
  `PUT /api/memory/provider` (readiness-gated selection, core sentinels clear),
  `POST /api/memory/reset` (`all|memory|user` regular-file deletion),
  `GET /api/memory/providers/{name}/config?surface=declared` (write-only secrets,
  presence flags, flat JSON + config fallback, placeholders/options; `storage=provider`
  reads through a registered provider's `read_config_fields` and reports provider
  placeholders),
  `PUT /api/memory/providers/{name}/config` (type coercion/validation before
  any write, flat JSON persistence, secret `.env` writes, provider activation,
  `storage=provider` delegates to `write_config_fields` with safe fail-closed semantics:
  load failure/parked 503, default/unimplemented writer 501, provider refusal 400, secrets written
  to `.env` and `memory.provider` switched only after the writer accepts), legacy
  `get_config_schema()` GET/PUT panels over registered providers with file/config value
  precedence, coercion, `save_config` hook and setup info.
- `POST /api/memory/providers/{name}/setup` validates the provider/manifest, optionally
  persists submitted legacy values when a registered provider owns the legacy schema, and runs
  declared manifest `external_dependencies` check/install/verify steps through the injectable
  `MemorySetupRunner` (shared `hermes_config::memory_setup`; default bounded subprocess runner
  with 20 s check / 300 s install timeouts, 4000-char output trim, shell only for install
  commands; fake-runner route tests). Declared pip deps use the runner's optional
  `prepare_python_dependencies` seam when supplied (`installed`/`restart_required`/`failed`),
  otherwise report a bounded `pip`/`not_run` row; no declared steps stays
  `no_declared_steps`/`executed: false`. Submitted values without a registered provider remain
  refused 400.
- Legacy `get_config_schema()` PUTs use the default `save_config` sentinel
  (`CONFIG_SAVE_FALLBACK`) to merge coerced non-secret values into `memory.<name>` when a
  provider does not override `save_config`, and re-check readiness (`provider_status` +
  `is_available`) before switching `memory.provider`; not-ready writes return 400 without
  activation.
- `GET /api/memory/providers/{name}/oauth/status` and `POST .../oauth/start` run through the
  injectable `MemoryProviderOAuthFlow` seam; provider names are validated as identifiers and the
  default driver distinguishes unknown providers (404), installed providers without
  `oauth_flow.py` (404 unsupported), and installed providers declaring `oauth_flow.py` (500:
  Python provider runtime not loaded); status/start error kinds map 404/500.
- `/api/config/schema` exposes dynamic `memory.provider` select options: `""` (built-in) plus
  discovered installed providers plus the currently configured provider (even if removed from
  disk).

### Background execution, bounds and profile scope (`crates/tools/src/{memory_bounds,memory_scope,memory_provider}.rs`)

- **Deterministic stuck-call admission gate** (`memory_bounds.rs`): process-wide
  `StuckCallGate` instances for prefetch (`shared_prefetch_gate`) and background
  sync/queue-prefetch (`shared_background_gate`) keyed by `(profile home, provider)` with
  upstream limits (`MAX_STUCK_CALLS=4`, `PROBE_INTERVAL_SECONDS=60`, `MAX_INFLIGHT_CALLS=16`).
  The clock is injectable (`MemoryClock`, `ManualClock`), `enter`/`leave` match the upstream
  half-open probe/orphan-success semantics, and managers accept isolated gates through
  `with_call_gates` for deterministic tests.
- **Bounded external prefetch**: external providers run through the injectable
  `PrefetchRunner` (default `ThreadPrefetchRunner`: named detached thread + timeout, default
  8 s via `with_prefetch_timeout`). A timed-out call keeps running detached and holds its gate
  entry until it returns; later turns skip it while the gate is closed. Builtin prefetch stays
  inline. Recall spill still applies to completed external prefetch results.
- **Serialized background executor**: injectable `BackgroundExecutor` seam with a single-worker
  `ThreadedBackgroundExecutor` (FIFO writes/prefetches, bounded drain, explicit abandoned-work
  report) and a deterministic `ManualBackgroundExecutor`. `with_background_executor` makes
  `sync_all`, `queue_prefetch_all` and `commit_session_boundary` queue FIFO tasks; background
  provider calls pass the stuck-call gate; `flush_pending_timeout` waits without closing,
  `shutdown_all` drains within `with_drain_timeout` (default 5 s) and records
  `shutdown_drain_state()` (`status`, `abandoned_writes`, `abandoned_prefetches`,
  `active_tasks`, `to_json`); provider shutdown skips a provider lock owned by a wedged
  detached task, and foreground hooks/tool calls wait only briefly (250 ms) for a busy
  provider lock and skip it rather than hanging on a wedged detached call. The default remains
  inline for backward-compatible hosts.
- **Profile multiplexing and instance claim guard** (`memory_scope.rs`):
  `InstanceClaimRegistry` refuses the same live provider instance for another profile home
  (same-home managers share the claim; released on `drop_provider`/manager drop);
  `initialize_all` drops a refused provider and `initialize_for_agent` reports the upstream
  warning through a say sink. Tool calls and lifecycle hooks (`prefetch`, `queue_prefetch`,
  `sync_turn`, `on_turn_start`, `on_session_end`, `on_session_switch`, `on_pre_compress`,
  `on_memory_write`, `on_delegation`, session boundary) refuse callers naming another profile
  (explicit keyword or bound profile secret scope) with the generic model-facing tool error
  and a stderr log, while unbound single-profile callers keep the legacy fallback.

### Query rewrite model call (`crates/tools/src/memory_query_rewrite.rs`)

- Production `memory_query_rewrite` call matching upstream `plugins/memory/query_rewrite.py`:
  bounded head/tail user prompt wrapped as a JSON string under the upstream system prompt,
  `AuxiliaryTaskClient` on the `auxiliary.memory_query_rewrite` task with `max_tokens: 96`
  and `temperature: 0`, response normalization/validation through `normalize_rewrite`, and
  deterministic empty fallback on backend error or invalid output (callers keep the original
  query). `MemoryQueryRewriteBackend` is an injectable async seam;
  `AuxiliaryMemoryQueryRewriter` implements `QueryRewriter` (blocking bridge safe inside a
  live runtime) and can be injected into `MemoryManager`/`MemoryTurnHooks`; it is not
  auto-wired into hosts because upstream providers opt into query rewriting explicitly.

### Compression hook (`crates/runtime/src/manual_compress.rs`, CLI `/compress`, background review)

- Manual `/compress` builds summary requests with provider context on the interactive CLI
  path (`prepare_manual_with_memory_context` / `apply_manual_memory_context`; preview and
  no-change plans never trigger provider hooks). `compression.checkpoint_required` is enforced
  fail-closed on manual compression (`BLOCKED_MISSING_PREREQUISITE` incapable/failure message),
  otherwise provider context is best-effort. The CLI `InteractiveTools` dispatcher now forwards
  `supports_memory_pre_compress_checkpoint`/`memory_pre_compress` to the inner tool set so
  automatic interactive turn-loop compaction sees provider context too. Background-review
  compaction passes provider context through `ReviewTools::memory_pre_compress` best-effort
  while keeping detached forks exempt from the required checkpoint gate
  (`review_compaction_policy` forces `checkpoint_required=false`).

See `docs/parity/BACKGROUND_REVIEW_PARITY.md` for the background-review depth slice.

## Remaining gaps (not in this slice)

- **Provider code loading**: external Python provider plugins, project plugin
  opt-in, pip entry points, catalog installs and dependency admission/PM repair are not
  executed. `MemoryProviderRegistry` now has a profile-aware `ProviderLoader` fallback in
  addition to static factories; CLI/gateway default registries still register no external
  providers, so a configured name reports parked/dependency/unavailable guidance (built-in
  memory still works).
- **Background execution and bounds**: bounded prefetch timeout, stuck-call admission gates,
  injectable executor/runner/clock seams, queue/drain state and the instance-claim/profile-scope
  guards are implemented as above. Hosts that want non-blocking fan-outs must inject
  `ThreadedBackgroundExecutor` via `MemoryManager::with_background_executor`; CLI/gateway default
  manager construction still uses the inline executor so existing turn-completion tests and
  provider write ordering stay deterministic. No real daemon pool is shared across managers.
- **Query rewrite model call**: the production auxiliary `memory_query_rewrite` route, prompt and
  normalization/fallback are implemented; the rewriter is still opt-in through `QueryRewriter`
  rather than auto-wired into default provider loading (external plugin providers are not loaded).
- **Compression hook**: automatic turn-loop compaction, interactive CLI manual `/compress` and
  background-review fork compaction now pass provider context through (review forks exempt the
  required gate); RPC `session.compress` still calls `prepare_manual` with empty context because
  `ProfileBackend` does not yet attach an external memory manager to its tools.
- **Dashboard/provider setup extras**: Python provider dependency preparation
  (`hermes pm install`, pyproject/manifest admission) is exposed only as the optional
  `MemorySetupRunner::prepare_python_dependencies` seam; default builds still render the
  `pip`/`not_run` row (declared pip deps are guidance only). Manifest
  `external_dependencies` check/install commands run via the injectable runner. Provider OAuth
  routes are seams only — `oauth_flow.py` is detected from installed metadata, but provider
  modules are not executed and the default driver returns 404/500 as above. `storage=provider`
  and legacy `get_config_schema()` panels still require a native provider registered in the
  dashboard memory registry; legacy PUT config fallback/readiness re-check are now enforced,
  while full upstream multiplex profile-switch/secret-scope transfer semantics are not ported.
- **Gateway manager cache bounds**: shutdown/eviction runs synchronously inline (no
  background drain thread); cache key uses the turn's initial session id (mid-turn session
  rotation re-keying is not observed); eviction does not re-enter a per-profile runtime scope
  because this port serves one profile per listener.
- **Background review extras still open**: managed local idle deferral/preempted-review requeue,
  curator ownership/pin/lock delete guards beyond the outright delete refusal, `/refine`, and
  parent-tool handler dispatch for configured `extra_tools` (admission/prompt/deny are wired,
  invocation fails closed without a host handler). See `BACKGROUND_REVIEW_PARITY.md`.

## Tests added

- `crates/config/src/memory_provider.rs` unit tests: sentinels/name safety,
  selection/profiles/prefetch spill parsing, legacy merge, migration notices,
  plugin discovery/schema/status/missing rows, env writer validation/quoting.
- `crates/config/src/profile_memory_config.rs` unit tests: active provider
  safety, private directory/flat JSON copy, clone notice behavior/malformed config,
  external-provider detection (literals/env refs/core sentinels), env-ref effective
  provider resolution through the profile scope, lifecycle hook invocation on create/rename
  (including panicking hook best-effort).
- `crates/config/src/secret_scope.rs` unit tests: profile-only scope/values-hidden Debug,
  fail-closed bound scope vs caller env, nested scope restore/unwind, applied external
  secret-source merge.
- `crates/tools/src/memory_provider.rs`, `memory_context.rs`,
  `memory_turn.rs`, `crates/tools/tests/memory_provider.rs`: fake-provider
  lifecycle/prefetch/rewrite/sync/recall, single-external slot/failed schema/core
  reserved names, subagent suppression + checkpoint, panic isolation, memory
  write bridge (single/batch/patch), egress scrubbing, tool exposure/routing,
  Tools system-prompt/mirror integration, registry availability/initialization,
  query rewrite validation, trivial prompts, fencing/scrubber, turn hooks; registry
  profile lifecycle hooks with hydrated profile secrets/env-ref selection and best-effort
  provider-hook panic isolation.
- `crates/cli/tests/memory_provider_cli.rs`: status installed/missing/env hint,
  left-core migration output, schema setup config/env persistence, unknown
  provider guidance, interactive picker/by-number/Enter-keeps-builtin, builtin
  sentinel clearing.
- `crates/cli/tests/memory_dashboard.rs`: auth gate, status payload, readiness
  selection, declared config read/write/secret redaction/presence, invalid PUT
  leaves secrets/config untouched, reset target deletion, built-in selection.
- `crates/gateway/src/api_server/memory_sessions.rs` unit tests: deterministic logical-clock
  checkout/checkin exclusivity, displaced loser shutdown, retry-horizon expiry, idle TTL/LRU
  eviction, close_all shutdown, config bounds.
- `crates/gateway/src/api_server/dashboard/memory_runtime.rs` unit tests: command
  tokenization/quote errors, output trimming, default runner spawn error/shell echo,
  fail-closed default OAuth driver.
- `crates/gateway/src/api_server/dashboard/memory_tests.rs` loopback tests: `storage=provider`
  read/placeholder/write/clear/activation, corrupt/refused/unregistered/no-writer/parked
  fail-closed paths, legacy `get_config_schema()` GET/PUT coercion/secret/setup-values,
  setup dependency runner success/failure/auth/pip/unknown/refused-values, OAuth
  status/start seam/error mapping, dynamic schema options, dashboard profile create/rename
  lifecycle hooks with profile secrets.
- `crates/gateway/src/api_server/surface_tests.rs` loopback test: gateway cache reuses one
  provider manager across two session turns (single init, queued prefetch recall delivered
  to the second model request).
- `crates/gateway/src/background_review.rs` unit tests: review provider tools and
  memory-write mirroring through a fake external provider; `read_file` profile-skill read marks
  (full vs partial vs non-skill refusal), input-budget resolution, routed/same-model
  reasoning-effort tuning and one-shot warnings, extra-tools whitelist/prompt/deny, and
  off/on/verbose summary formatting.
- `crates/runtime/tests/model_budget.rs`: aggregate input budget stops before the next provider
  call while preserving history; disabled budget stays unbounded.
- `crates/gateway/src/api_server/dashboard/memory_tests.rs`: legacy `save_config` config
  fallback + readiness refusal/activation, pip dependency preparation seam status/failure.
- `crates/config/src/memory_provider.rs` / `memory_setup.rs` / `auxiliary_config.rs` / `review.rs`:
  parked/dependency/OAuth metadata notices, shared setup runner, auxiliary extras/raw effort,
  notification mode/platform override.
- `crates/tools/tests/memory_provider.rs`: registry loader runtime/lifecycle resolution and
  parked/dependency refusal messages.
- `crates/cli/tests/memory_provider_cli.rs`: parked status output and setup dependency guidance.
- `crates/cli/tests/background_review.rs`: `display.memory_notifications` off/verbose end-to-end.
- `crates/cli/src/memory_host.rs` unit tests: registry injection, provider tool/prompt
  attachment and memory turn hooks through the CLI host helper; manual `/compress` provider
  context helper (missing/v1/v2 checkpoint gate semantics, best-effort failure, evidence input).
- `crates/runtime/tests/memory_checkpoint.rs`: automatic compaction passes raw/evidence
  rows and composes the escaped provider context into the summary request;
  `checkpoint_required` capability/provider failures block the turn without summarizing;
  best-effort failures still compact.
- `crates/tools/tests/memory_depth.rs`: v2 require signal/failure propagation, legacy
  capability/raw input, strict context redaction/bounding, private external recall spill
  and opt-in ceiling, no builtin spill, turn-hook metadata/recall indicator, boundary
  ordering and teardown claim idempotence; bounded prefetch timeout/late completion gate,
  manual background executor FIFO queue/drain and late-submit rejection, deterministic
  stuck-call gate skip/recovery, threaded shutdown drain timeout with abandoned counts,
  caller-profile refusal/allowance and instance-claim refusal/release.
- `crates/tools/src/memory_bounds.rs` unit tests: deterministic gate close/probe/inflight/orphan
  semantics, threaded executor FIFO drain and timeout abandonment, manual executor/prefetch
  runner seams.
- `crates/tools/src/memory_scope.rs` unit tests: home-key comparison, instance claim conflicts
  and owner release, caller-scope refusal with explicit home and bound secret scope.
- `crates/tools/src/memory_query_rewrite.rs` unit tests: prompt/caps/normalization, long-input
  bounding, invalid/error fallback and original-query preservation, runtime-safe blocking
  bridge, and a loopback HTTP test through `auxiliary.memory_query_rewrite`.
- `crates/runtime/src/manual_compress.rs` unit test: provider context embeds in ready manual
  summary requests and preview skips it; empty/updated context application.
- `crates/gateway/src/background_review.rs` unit test: review compaction provider context is
  best-effort, forks never arm the required checkpoint gate, best-effort failure is empty, and
  skills-only reviews carry no provider context.
