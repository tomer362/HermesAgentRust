# Agent core remainder depth 2: proxy sources, prompt-cache lifecycle, checkpoints, coding context, LSP installs and completion/aux hooks

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/proxy_sources/iron_proxy.py`, `agent/prompt_cache_lifecycle/{replay,in_flight,warmer}.py`,
`agent/prompt_cache_clock.py`, `agent/checkpoints/maintenance.py`,
`agent/coding_context.py`, `agent/context_breakdown.py`, `agent/context_file_sources.py`,
`agent/lsp/{install,servers,cli}.py`, `agent/completion_notices/rendering.py`,
`agent/auxiliary_hooks.py`, `agent/auxiliary_client.py`, plus their tests and
`docs/parity/{AGENT_OBSERVABILITY,AGENT_RELIABILITY,CHECKPOINTS_ROLLBACK,STATUS_DEEP_PROBES}_PARITY.md`.

This slice keeps shared central-file edits narrow, adds no `unsafe` code, leaves `PORT_SPEC`
untouched, and preserves existing behavior/tests.

## Implemented

### Proxy sources registry, config, bootstrap and egress status seams

Module `crates/config/src/proxy_sources.rs` (re-exported as `hermes_config::proxy_sources`):

- Provider registry matching upstream `agent/proxy_sources/iron_proxy.py`: bearer providers,
  non-Authorization header providers with aliases (`GEMINI_API_KEY`/`GOOGLE_API_KEY`, Anthropic
  `x-api-key`, Azure `api-key`), uncovered SigV4/OAuth provider warnings, default allowed hosts,
  default SSRF upstream deny CIDRs (explicit opt-out supported), management key env/port offset
  and allowlisted/stripped subprocess env vocabulary.
- `TokenMapping` load/write round-trip for `mappings.json` (version 1, bearer defaults for
  pre-header files, 0600 private write), `discover_provider_mappings_with` over an injectable
  [`SecretSource`] with injectable token minting, `merge_mappings` (preserve tokens or rotate) and
  `discover_uncovered_providers_with`.
- v0.39 `proxy.yaml` builder (`build_proxy_config`) with allowlist/secrets transforms
  (`require: true`, query matching, no body matching), management listener, ephemeral metrics/DNS
  listeners and SSRF deny list; YAML rendering/writing 0600 via `write_proxy_config`; bootstrap
  (`bootstrap_config`) writes proxy.yaml + mappings.json + management token.
- Injectable bootstrap seams: `CommandRunner` + `ensure_ca_cert_with` (openssl genrsa/req,
  generated key staged 0600, cert 0644), `ensure_management_token_with` (`management.token`
  0600), `ensure_audit_log` (0600 pre-create, fail-closed wording), `build_proxy_subprocess_env_with`
  (allowlisted infra env + mapped secrets, alias mirroring, proxy-recursion stripping, optional
  fail-closed secret refresh callback and `allow_env_fallback` behavior).
- Management reload `reload_proxy_with`: pidfile/running check, management listener/token read,
  `POST /v1/reload` with bearer token, exact 401/422/unreachable messages, bounded 500-char error
  body, never includes the management token. `ProxyHttpClient` is injectable; the built-in
  `LoopbackHttpClient` talks plain HTTP to the loopback management listener with timeouts and
  bounded reads.
- Egress status (`crates/config/src/egress.rs`) now exposes an injectable `EgressProbe` seam
  (binary resolution/version, pid liveness, port listening, configured secret lookup) with
  `format_status_text_with` / `status_payload_with` / `status_lines_with`; production wrappers
  keep the existing behavior.

### Prompt-cache host clock payload, HTTP replay transport and in-flight arming

- `crates/providers/src/prompt_cache_lifecycle/clock.rs`: `cache_window_payload`,
  `stored_cache_window_payload` (validates session/generation/route, learned rule lookup) and
  `render_prompt_cache_line` (warm/maybe-warm/expired/unknown, tier-pending, learned and
  warming-off suffixes with injectable `now`).
- `crates/providers/src/prompt_cache_lifecycle/transport.rs`: `HttpWarmReplay` implements the
  existing `WarmReplay` seam with an injectable `ReplayHttp` transport. It prepares the bounded
  replay body (chat cap / Anthropic `max_tokens: 1`, non-streamed, flattens `extra_body`, moves
  `extra_headers` to headers, never sends client-only fields), resolves Chat Completions and
  Anthropic Messages endpoints, sends credentials only in headers (`Bearer` / `x-api-key` +
  `anthropic-version`), treats non-2xx as redacted errors, parses usage via the shared normalizer
  and derives upstream identity; `ReqwestReplayHttp` is the production blocking HTTP adapter
  (bounded 1 MiB response).
- `crates/providers/src/request_trace.rs`: `RequestTrace` now supports fail-isolated subscribe
  listeners notified after each final request body is recorded. `PromptCacheHost` subscribes and
  arms its in-flight keep-alive window (`start_in_flight`) from the recorded request body,
  bounded by the same clock/economics/timer rules; explicit `record_attempt` / `record_response`
  still use caller-supplied clocks.
- CLI chat and gateway API turns now build `HttpWarmReplay` when the route carries an API key, so
  live timer firings send bounded replays instead of failing open with "transport unavailable".

### Checkpoints auto-maintenance, clear helpers and footprint notice

Module `crates/tools/src/checkpoints/maintenance.rs`:

- `prune_checkpoints` prunes legacy archives, pre-v2 shadow repos and v2 metadata-backed project
  refs (deletes project metadata refs, index, ledger and project metadata), reclaims Git history
  when needed, enforces `max_total_size_mb` via bounded `Pruner` rounds, and reports
  `{scanned, deleted_orphan, deleted_stale, errors, bytes_freed}`.
- `maybe_auto_prune_checkpoints` stamps `.last_prune` before pruning and short-circuits inside
  `min_interval_hours` using an injectable `Clock`; corrupt markers are treated as no prior run.
  `auto_prune_from_config` reads `checkpoints:` and never deletes orphans unattended.
- `clear_all` / `clear_legacy` provide lock-protected library maintenance helpers.
- `checkpoint_footprint_notice` / `checkpoint_footprint_notice_from_config` render the upstream
  opt-out notice when an enabled store sits at/above `max_total_size_mb`.
- Startup wiring: CLI chat calls auto-prune and prints the footprint notice for interactive chat
  when applicable; gateway serving calls auto-prune once at startup.

### Coding context and context-breakdown projections

- `crates/runtime/src/coding_context.rs`: pure `ContextProfile`/`RuntimeMode` data,
  `CodingMode` alias normalization, surface/interactive gating, project-marker and git-code-file
  detection with `$HOME`/temp-root guards, injectable `GitProbe` (`SystemGitProbe` bounded
  2.5s; fake probe in tests), project facts detection (manifests, lockfile package managers,
  verify commands, context files), workspace snapshot block (branch/upstream/ahead-behind,
  dirty counts, linked-worktree line without primary path, recent commits, facts), model edit
  format steering, prompt parts (brief/workspace/operator instructions) with todo-sentence
  handling, focus-only toolset selection including enabled MCP server names, skill-category
  demotion, and JSON projection.
- `crates/runtime/src/reliability/context.rs`: read-only `ContextFileSource` manifest with
  priority ordering (`.hermes.md`/`HERMES.md`, `AGENTS.md` chain, `CLAUDE.md`, `.cursorrules`,
  profile `SOUL.md`), statuses (`loaded`/`truncated`/`shadowed`/`empty`/`unreadable`), and
  `render_context_file_lines`.
- SQLite `SessionExportMetadata` now projects `tool_names`, `prompt_cache_clock` and
  `prompt_cache_generation` (compaction count).
- RPC `session.context_breakdown` and `session.stats` now include persisted `tools[]` pin
  schemas (object pins used directly; legacy name-only pins resolved through the tool registry),
  `context_files` for the session workspace/profile, and `prompt_cache` projected from the saved
  clock event checked against the session's saved route and compaction generation.

### LSP managed Node installs and selection tiers

- `crates/tools/src/lsp/install.rs`: pinned `INSTALL_RECIPES` (exact npm/go/manual versions,
  TypeScript SDK co-install), server-id recipe aliases, strategies (`auto`/`manual`/`off`),
  package-manager parsing (`npm`/`pnpm`/`yarn`, unknown fails closed), injectable `CommandRunner`
  (`SystemCommandRunner` bounded timeout, piped output) and `InstallEnv` (home, PATH dirs,
  environment, platform, strategy, package manager).
- Managed install flow: staging under `<home>/lsp/` with `lsp/bin/` links/copies, Windows
  `.cmd`/`.exe`/`.bat` candidates preferred over bare shims, npm installed through managed PM
  Node/npm from `facts.json` (`managed_node::managed_node_dirs_in`) or configured user PATH for
  explicit pnpm/yarn (never silently falling back to npm), Go installs with `GOBIN` staging,
  per-package result caching and locking, manual/off probe-only behavior, `detect_status`
  (`installed`/`missing`/`manual-only`), `node_executable` selection tiers and managed
  `node_env`.
- `servers::spawn_command_with_installer` adds the installer fallback tier after config override
  and PATH; `LspService` uses it with the profile's `lsp.install_strategy` and
  `lsp.package_manager` (new field parsed from config).
- `crates/cli/src/lsp_cmd.rs` adds `hermes lsp status [--json]`, `list [--installed-only]`,
  `install <server>`, `install-all [--include-manual]` and `which <server>`.

### Completion-notice fallback rungs and auxiliary call hooks

- `crates/runtime/src/completion_notices/rendering.rs`: config-level `model_not_found` notice
  (`delegation_model_not_found_notice`/`notice_lines`, once per batch or single dispatch,
  requires configured model name plus model-not-found phrase, mentions missing fallback chain),
  `auto_resume_lines` (scheduled resume sentence with attempt/give-up time, give-up tail/hand
  continuation line) and `failure_recovery_lines` (`content_policy_blocked` and non-retryable
  reason remedies) wired into batch failed tasks; `format_async_delegation_with_config` /
  `format_process_notification_with_config` accept an explicit `delegation:` config block while
  existing entry points remain.
- `crates/runtime/src/auxiliary_hooks.rs`: `pre_auxiliary_call` / `post_auxiliary_call` event
  constants, parent turn identity and base payload builder (`aux_task`, request id, retry/api
  call counts, provider/model/base URL/api mode/streaming/started_at/message_count/plugin id),
  pre request payload (messages, system prompt, tool count, approx tokens/chars, max tokens,
  sanitized request body) and post outcome payload (duration, error/error_type, finish reason,
  normalized usage with `prompt_tokens`/`total_tokens`, response assistant message counts), plus
  fail-open observer invocation. `AuxiliaryTaskClient` accepts `with_aux_hooks` and fires the
  pair once per physical attempt across transient retries and fallback-chain candidates.

## Deterministic tests

All new tests are deterministic and injectable (fake runners/probes/HTTP/seams, tempdirs,
in-memory clocks, loopback listener only where HTTP framing is exercised; no external network
or correctness sleeps).

- `crates/config/src/proxy_sources.rs`: registry/aliases/uncovered discovery, token merge/rotate,
  mappings round-trip and legacy bearer defaults, v0.39 config schema/YAML/deny opt-out, private
  bootstrap files + injected CA runner + management token reuse/force, allowlisted env + fail
  closed refresh shortfall, reload HTTP mapping/redaction, loopback HTTP framing.
- `crates/config/src/egress.rs`: injected probe running/uncovered-provider status test.
- `crates/providers/src/prompt_cache_lifecycle/clock.rs`: stored payload route/changed/compacted
  checks and context line warm/maybe-warm/expired/unknown/learned/tier-pending rendering.
- `crates/providers/src/prompt_cache_lifecycle/transport.rs`: chat replay capped body, bearer
  and extra headers, usage parsing/upstream; Anthropic endpoint and `x-api-key`; error redaction.
- `crates/providers/src/prompt_cache_lifecycle/host.rs` + `request_trace.rs`: trace subscription
  arms in-flight warming; listener panic isolation.
- `crates/providers/src/auxiliary_client.rs`: hooks fire pre/post per attempt and fallback with
  `aux_task`, matching request ids, failed-attempt error payload and successful usage payload.
- `crates/runtime/src/coding_context.rs`: mode aliases, marker/git-code/home/temp detection,
  focus-only toolset selection with MCP names, workspace block/dirty facts/worktree privacy,
  prompt part order/edit guidance/instructions/skill demotion, status parser.
- `crates/runtime/src/reliability/context.rs`: context-file priority, shadowing, SOUL statuses,
  rendered lines.
- `crates/runtime/src/completion_notices/rendering.rs`: model-not-found single/batch/fallback
  cases, auto-resume and failure-recovery lines.
- `crates/tools/src/lsp/install.rs`: recipe pins/aliases/manager parsing, manual/off probe-only,
  managed npm install/link/cache, pnpm fail-closed without npm fallback, Windows wrapper
  preference, Go staging, managed Node selection over user PATH.
- `crates/tools/src/checkpoints/maintenance.rs`: marker/interval idempotency, config auto-prune
  switch, stale ref pruning with Git (skips when Git absent), footprint notice bytes/cap,
  clear legacy/clear all.
- `crates/rpc/src/session_ops.rs`: stored prompt-cache route/compaction projection and session
  context-file projection.
- `crates/cli/src/lsp_cmd.rs`: status registry/config payload and configured install strategy.

## Known gaps / parity notes

- **Proxy sources**: `hermes egress` start/stop/install/PM binary download/GPG signature
  verification, Docker backend mapping injection and process spawning are not ported; this slice
  provides the registry/config/bootstrap/reload/status seams. Token version cache and nonce-based
  PID recycling checks remain host-side gaps; `LoopbackHttpClient` does not decode chunked
  responses beyond returning the bounded body.
- **Prompt cache**: live host replay transport derives auth from the route's existing API key
  and sends standard Chat/Anthropic headers; custom `extra_headers`, TLS/CA overrides,
  `key_cmd`/OAuth refresh and provider-specific signing are not forwarded to the replay client.
  Agentless `context_breakdown` reports the stored cache window but `learned` rule display and
  `tier_pending`/`warming_off` flags are not reconstructed for agentless sessions. Gateway hosts
  remain per-request rather than cached per session, and `cache_warm` auxiliary hook events are
  not emitted by the replay transport.
- **Checkpoints**: auto-prune is wired into CLI chat and gateway serving; cron/daemon ticker
  housekeeping and the footprint notice on non-CLI surfaces remain unwired. Prune retention
  cutoff uses the system clock (the injectable clock covers the auto-prune marker/interval).
  Container-backend refusal, CLI `/diff session`, gateway transcript rewind and Windows orphan
  identity detection remain as documented in `CHECKPOINTS_ROLLBACK_PARITY.md`.
- **Coding context**: the module and projection are implemented but not yet wired into
  CLI/gateway prompt assembly or toolset selection; callers must resolve `RuntimeMode` and pass
  `workspace_block` to keep the snapshot stable across turns. Context file manifest approximates
  upstream discovery/scan statuses (no injection threat scan or install-tree suppression), and
  CLI `/context` rendering does not yet print context-file/prompt-cache lines.
- **LSP**: npm auto-install requires the managed npm facts entry to exist (no PM bootstrap),
  pip tool recipes are not implemented, and release download/checksum verification is upstream
  PM territory. `LspService` uses the system runner (no injectable runner field yet) and
  `hermes lsp restart` is omitted (no process-global service registry).
- **Completion/aux**: default `format_process_notification` does not read profile delegation
  config, so hosts must use `format_process_notification_with_config` to surface the
  model-not-found notice; auto-resume scheduler/durable ledger and live transcript attribution
  remain unported. Auxiliary hook observer is an injected seam; CLI/gateway plugin runtimes are
  not yet adapted to forward it and the cache-warm replay path does not fire hooks.

## Depth 3 extension

See `AGENT_CORE_REMAINDER_DEPTH3_PARITY.md` for the proxy lifecycle/install/Docker egress posture, prompt-cache replay hooks/agentless flags/gateway host reuse, and checkpoint ticker/prune-clock/footprint/`/diff session`/container-refusal/gateway-rewind slice.
