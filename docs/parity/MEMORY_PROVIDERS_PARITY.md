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

### Provider abstraction, manager and turn hooks (`crates/tools/src/{memory_provider,memory_context,memory_turn}.rs`)

- Provider-agnostic `MemoryProvider` trait with the upstream lifecycle:
  `initialize`, `is_available`, `unavailable_reason`, `system_prompt_block`,
  `prefetch`, `queue_prefetch`, `recall_status`, `sync_turn`,
  `get_tool_schemas`, `handle_tool_call`, `shutdown`, `query_rewrite`,
  `on_turn_start`, `on_session_end`, `on_session_switch`, `on_pre_compress`
  (checkpoint API v1/v2 + `require_checkpoint`), `on_delegation`,
  `on_memory_write`, `get_config_schema`, `save_config`,
  `read_config_fields`/`write_config_fields`.
- Injectable `MemoryProviderRegistry` (name -> constructor) and profile
  manager construction with availability warning reason and provider
  initialization; hosts/tests can register deterministic fake providers.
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
  systemd/gateway `.env` hint, installed plugin list with active marker, and
  migration notices/install commands for missing providers.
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
- New dashboard routes (authenticated by the existing gate):
  `GET /api/memory` (active provider, status rows, built-in file sizes),
  `PUT /api/memory/provider` (readiness-gated selection, core sentinels clear),
  `POST /api/memory/reset` (`all|memory|user` regular-file deletion),
  `GET /api/memory/providers/{name}/config?surface=declared` (write-only secrets,
  presence flags, flat JSON + config fallback, placeholders/options),
  `PUT /api/memory/providers/{name}/config` (type coercion/validation before
  any write, flat JSON persistence, secret `.env` writes, provider activation,
  `storage=provider` → 501 unsupported with no side effects).

## Remaining gaps (not in this slice)

- **Provider code loading**: external Python provider plugins, project plugin
  opt-in, pip entry points, catalog installs, parked-provider re-enable and
  dependency admission/PM repair are not executed/ported. `MemoryProviderRegistry`
  provides the native injection seam; CLI/gateway default registries register no
  external providers yet, so a configured name reports unavailable/migration
  guidance (built-in memory still works).
- **Background execution and bounds**: provider fan-outs run synchronously;
  upstream's daemon sync executor, queue/drain state, prefetch timeout,
  stuck-call admission gate, spill-on-runaway-recall and profile multiplexing
  instance-claim guard are not ported.
- **Query rewrite model call**: upstream `rewrite_memory_query` calls the
  auxiliary `memory_query_rewrite` LLM route; this port implements deterministic
  normalization/validation plus the injectable `QueryRewriter` seam, not the
  LLM call itself.
- **Compression hook**: `MemoryManager::on_pre_compress` (v1/v2 checkpoint) exists
  and is tested, but the runtime compaction loop does not yet call it (no
  `checkpoint_required` memory-provider gate).
- **Dashboard/provider setup extras**: provider setup commands and dependency
  installation (`POST /api/memory/providers/{name}/setup` is a bounded
  status/declaration report only; submitted setup values are refused in favor of
  `PUT .../config`), memory-provider plugin OAuth/login hooks, `storage=provider`
  provider-owned writers (no code load), `memory.provider` dynamic options in
  `/api/config/schema`, and legacy `get_config_schema()` panels beyond
  `config_schema.json` are not ported. The generic provider OAuth/token status
  routes (`/api/providers/oauth*`) are now ported as a bounded dashboard slice
  (`crates/gateway/src/api_server/dashboard/providers_admin.rs`) for the curated
  provider catalog, not for arbitrary memory-provider plugins.
- **Profile lifecycle hooks**: `on_profile_created`/`on_profile_renamed` provider
  callbacks and secret-scope hydration for provider hooks are not invoked (native
  provider code is not loaded); config/state cloning is ported.
- **Gateway manager cache**: upstream `ApiServerMemorySessions` keeps a provider
  manager per session across turns; gateway turns build/initialize a manager per
  turn instead (CLI interactive/one-shot keep one manager for the session).

## Tests added

- `crates/config/src/memory_provider.rs` unit tests: sentinels/name safety,
  selection/profiles/prefetch spill parsing, legacy merge, migration notices,
  plugin discovery/schema/status/missing rows, env writer validation/quoting.
- `crates/config/src/profile_memory_config.rs` unit tests: active provider
  safety, private directory/flat JSON copy, clone notice behavior/malformed config.
- `crates/tools/src/memory_provider.rs`, `memory_context.rs`,
  `memory_turn.rs`, `crates/tools/tests/memory_provider.rs`: fake-provider
  lifecycle/prefetch/rewrite/sync/recall, single-external slot/failed schema/core
  reserved names, subagent suppression + checkpoint, panic isolation, memory
  write bridge (single/batch/patch), egress scrubbing, tool exposure/routing,
  Tools system-prompt/mirror integration, registry availability/initialization,
  query rewrite validation, trivial prompts, fencing/scrubber, turn hooks.
- `crates/cli/tests/memory_provider_cli.rs`: status installed/missing/env hint,
  left-core migration output, schema setup config/env persistence, unknown
  provider guidance, interactive picker/by-number/Enter-keeps-builtin, builtin
  sentinel clearing.
- `crates/cli/tests/memory_dashboard.rs`: auth gate, status payload, readiness
  selection, declared config read/write/secret redaction/presence, invalid PUT
  leaves secrets/config untouched, reset target deletion, built-in selection.
- `crates/gateway/src/background_review.rs` unit test: review provider tools and
  memory-write mirroring through a fake external provider.
- `crates/cli/src/memory_host.rs` unit test: registry injection, provider tool/prompt
  attachment and memory turn hooks through the CLI host helper.
