# Agent core remainder depth 3: proxy lifecycle/Docker egress, prompt-cache hooks/host reuse, checkpoint housekeeping

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Extends
[`AGENT_CORE_REMAINDER_DEPTH2_PARITY.md`](AGENT_CORE_REMAINDER_DEPTH2_PARITY.md) and
[`CHECKPOINTS_ROLLBACK_PARITY.md`](CHECKPOINTS_ROLLBACK_PARITY.md); shared central edits stay narrow,
no `unsafe`, `PORT_SPEC`/`TODO.md` untouched.

## Implemented

### Proxy sources: managed binary install, version cache, nonce-aware PID lifecycle, chunked loopback

- `crates/config/src/proxy_sources.rs`: `LoopbackHttpClient` now decodes HTTP/1.1
  `Transfer-Encoding: chunked` responses (case-insensitive header match, chunk extensions, trailers,
  bounded 64 KiB read) through `decode_loopback_response`. `CommandRunner` gained
  `run_with_env` (cleared child environment) so version/GPG/tar probes never inherit operator
  secrets; `SystemCommandRunner` overrides it. `build_proxy_subprocess_env_with` now copies only
  mapped provider names from a secret refresher (unrelated vault secrets no longer leak into the
  daemon env).
- `crates/config/src/proxy_lifecycle.rs`:
  - Pinned `0.39.0` release table matching `pm/lock.json` (darwin/linux x64/arm64 archive URL +
    SHA-256, `checksums.txt`, `checksums.txt.asc`, pinned `public-key.asc`); Windows remains
    unsupported as upstream.
  - `install_iron_proxy_with` with injectable `ProxyDownloader`, `ArchiveExtractor`
    (`TarCommandExtractor` production seam), `GpgVerifier` (`SystemGpgVerifier` ephemeral keyring;
    missing gpg/key import degrades with a warning, present-but-bad signature is fatal), runner and
    version cache. Verifies every pinned SHA-256, verifies `checksums.txt` covers the pinned archive
    hash/name, extracts to temp, publishes `<profile>/tools/iron-proxy/<version>/<target>/iron-proxy`
    atomically with `0755`; non-force reuses an existing binary.
  - `IronProxyVersionCache`: per-path non-empty `<binary> --version` cache with scrubbed env,
    invalidate/clear; empty/failed output is never cached.
  - `ProcessProbe`/`pid_alive_with`: nonce-in-`/proc/<pid>/environ` proof (current start nonce and
    persisted `iron-proxy.nonce` sibling, owner-checked), Linux `/proc/<pid>/cmdline` argv[0]
    basename, missing cmdline after liveness probe treated dead, `ps -o comm=` fallback.
    `SystemProcessProbe` reads `/proc/<pid>/stat` starttime and sends TERM/KILL via rustix.
  - `start_proxy_with`: injectable `DaemonSpawner`/`DaemonProcess`/`LifecycleRuntime`; idempotent
    when running, injects management key when config has a management listener, per-start nonce,
    `O_NOFOLLOW` 0600 pidfile/nonce/log handling, startup poll with configurable bind target,
    exit-immediately/timeout failures kill/reap, clean pidfile/nonce and include bounded log tail.
  - `stop_proxy_with`: idempotent; captures starttime before TERM, waits up to 5s with injectable
    clock/sleeper, suppresses SIGKILL when the PID was recycled, forgets pidfile/nonce;
    `reload_proxy_with_probe` wires the nonce-aware liveness check into `POST /v1/reload`.
  - `status_with`, `daemon_env_for_profile`, `find_iron_proxy_binary` (PATH then managed path).
- `crates/cli/src/egress_cmd.rs` + `Action::Egress`: `hermes egress install [--force]`, `start`,
  `stop`, `restart`, `reload`, `status [--show-tokens] [--json]`, `config`, `disable`. Start honors
  `proxy.enabled`, Bitwarden credential guards (disabled toggle, access-token/project pre-check,
  fail-closed fetch/shortfall) and `auto_install` via the pinned installer; production downloader
  uses the CLI bounded HTTP download seam.
- `crates/config/src/egress_docker.rs` + `egress.rs::docker_egress_plan[_with]`:
  pure Docker egress posture builder (`-v ca:/etc/ssl/certs/hermes-egress-ca.crt:ro`, host-gateway
  arg, HTTPS/HTTP proxy URLs, NO_PROXY, CA-bundle vars, `HERMES_EGRESS_PROXY`, `NODE_OPTIONS`
  sentinel, provider/alias/`HERMES_PROXY_TOKEN_*` tokens), enforce-refusal vs degraded warning for
  unconfigured/stopped/vanished-CA/empty-mappings, 24-hex reuse fingerprint,
  `parse_env_flag` pflag shorthand parsing, collision checks for `docker_forward_env`,
  `docker_env` and `docker_extra_args` (folded case), and `merge_egress_env` with `NODE_OPTIONS`
  append/conflicting-CA-mode stripping.
- `crates/exec/src/docker.rs` + `crates/tools/src/terminal.rs`: `DockerConfig.egress` posture
  injected into the start plan (CA bind mount, host args, merged env, `hermes-egress=<fingerprint>`
  label/filter), collision guards fail closed under enforcement, warnings when relaxed, config
  resolution computes the posture from the profile and includes its fingerprint in the backend cache
  key.

### Prompt cache: replay aux hooks, agentless flags, gateway per-session host reuse

- `crates/providers/src/prompt_cache_lifecycle/transport.rs`: `HttpWarmReplay` accepts an optional
  `AuxiliaryCallObserver` (`with_aux_hooks`, `with_aux_clock`). Every physical replay emits matching
  `pre_auxiliary_call` / `post_auxiliary_call` events with `aux_task="cache_warm"`, one
  `cache-warm-<uuid>` request id, the actual bounded wire body/max_tokens/message count/tool count,
  provider/model/base URL/api mode, and post outcome (finish reason, response model, normalized
  usage, assistant content/tool-call counts, or error) for HTTP/JSON/usage failures too; observers
  stay fail-open.
- `crates/providers/src/prompt_cache_lifecycle/{clock,warmer}.rs`: new
  `StoredWindowOptions` / `stored_cache_window_payload_with` reconstructs agentless
  `learned` (explicit route store path injectable), `tier_pending` (auto human-paced session still
  on 5m and not upgraded) and `warming_off` (session route currently in the missed-route state via
  `warming_disabled_for_session`) flags; existing API preserved.
- `crates/rpc/src/session_ops.rs` + `server.rs`: `session.context_breakdown` and
  `session.stats` project stored windows with the profile `cache_ttl`, session source pacing and
  `<profile>/cache/prompt_cache_routes.json` learned store.
- `crates/gateway/src/api_server/prompt_cache_sessions.rs` + `api_server/mod.rs`:
  `ApiServerPromptCacheSessions` parks one `PromptCacheHost` per
  `(profile, session, provider, base url, model, api mode, source, generation, cache flags, store
  path, hashed replay credential fingerprint)` with 128-entry LRU, 1h idle expiry and shutdown
  clear; gateway turns reuse the host (keeping timers/clock/route state across requests) and fall
  back to fresh construction when the key changes.

### Checkpoints: injectable prune clock, ticker housekeeping, footprint notices, `/diff session`, container refusal, gateway rewind

- `crates/tools/src/checkpoints/maintenance.rs`: `prune_checkpoints_with_clock` (wrapper keeps old
  signature); `maybe_auto_prune_checkpoints` passes its injected clock through to the retention
  cutoff.
- `crates/gateway/src/cron_ticker.rs`: `TickerHooks.housekeeping` per-profile cycle hook with panic
  isolation; built-in `checkpoint_housekeeping` runs `auto_prune_from_config` and returns report
  lines only on work/errors; wired in the gateway-hosted multi-profile ticker (`crates/cli/src/main.rs`
  hook) and standalone `hermes cron daemon` passes.
- Footprint notice on non-CLI surfaces: gateway startup logs/warns the notice, `hermes doctor`
  warns on an over-cap enabled store, and `GET /api/ops/checkpoints` includes `footprint_notice`.
  `checkpoint_footprint_notice_from_config` remains the shared helper.
- `crates/cli/src/interactive.rs`: `/diff session [--stat]` renders the cumulative
  checkpoint-baseline diff through `CheckpointManager::session_diff` (80-line bound, stat-only
  mode, not-enabled/container refusals) instead of falling through as unsupported.
- Container-backend refusal: `unsupported_backend_reason` /
  `unsupported_backend_reason_from_config` (`docker`, `modal`, `daytona`, `vercel_sandbox`);
  wired into CLI `/rollback` (listing prefixed, restore refused) and `/diff session`, messaging
  gateway `/rollback`, RPC `rollback.list` (`reason`), `rollback.diff`, `rollback.restore`,
  `rollback.session_diff`, and the RPC `/rollback` slash command.
- `crates/gateway/src/router.rs`: whole-tree `/rollback` now rewinds the session's newest user turn
  when the checkpoint was taken at/after that turn (via `rewind_after_rollback` using session
  export timestamps and `rollback_rewinds_newest_turn`), appending the chat-turn-undone line;
  file-scoped restores never rewind.

## Deterministic tests

All new tests use injected fakes/tempdirs/manual schedules/virtual clocks; no network, Docker,
real daemon, or correctness sleeps.

- `crates/config/src/proxy_lifecycle.rs`: pinned recipe metadata/targets, checksum mismatch,
  checksum-coverage and bad-signature rejection, full publish/executable/reuse flow with skipped-GPG
  warnings, version cache non-empty caching/invalidation, nonce/cmdline/missing-cmdline/ps liveness,
  start mgmt-token/env/nonce/pidfile/idempotency plus exit/timeout cleanup, stop recycle SIGKILL
  suppression, reload wrapper liveness.
- `crates/config/src/proxy_sources.rs`: chunked loopback response decoding/malformed rejection;
  refreshed-secret filtering.
- `crates/config/src/egress_docker.rs` + `egress.rs`: active posture args/fingerprint, off/degraded
  states, collision guard matrices/pflag parsing/NODE_OPTIONS merge, profile plan integration.
- `crates/exec/src/docker.rs`: egress mount/host/env/label/fingerprint injection and collision
  refusal.
- `crates/cli/src/egress_cmd.rs`: disable config edit preservation, proxy section defaults/refusal
  guards.
- `crates/providers/src/prompt_cache_lifecycle/transport.rs`: cache_warm pre/post hooks payload and
  id matching, error-path post event, observer panic isolation.
- `crates/providers/src/prompt_cache_lifecycle/tests.rs`: missed-route warming query matching.
- `crates/rpc/src/session_ops.rs`: agentless tier_pending/warming_off/learned projection.
- `crates/gateway/src/api_server/prompt_cache_sessions.rs`: host reuse shared-state, key misses on
  route/generation/credential, LRU bound and idle expiry.
- `crates/tools/src/checkpoints/maintenance.rs` + `tests.rs`: injected-clock retention cutoff,
  container refusal helper/config parsing.
- `crates/gateway/src/cron_ticker.rs`: housekeeping hook run/panic isolation and checkpoint marker
  pruning.
- `crates/gateway/src/router/tests.rs`: rollback chat-turn rewind helper.
- `crates/cli/tests/checkpoints_rollback.rs`: `/diff session` and `--stat` end-to-end.

## Known gaps / parity notes

- **Proxy sources**: full interactive `hermes egress setup` wizard and profile config enablement
  flags are not ported; install publishes to the native managed path rather than the Python PM
  generator/facts store. Dashboard/egress status still uses the shared `EgressProbe` status path for
  binary version/liveness (the lifecycle CLI/start/stop/reload surface uses the version cache and
  nonce probe). Windows iron-proxy targets remain unsupported.
- **Prompt cache**: live replay target still derives auth from the route's existing API key and
  standard Chat/Anthropic headers; custom `extra_headers` forwarding from the full provider config,
  TLS/CA overrides, `key_cmd`/OAuth refresh and provider-specific signing are not yet wired into the
  replay client. `cache_warm` hook emission is implemented at the transport seam, but CLI/gateway
  plugin runtimes do not yet pass their observer into `HttpWarmReplay`; `warming_off` is process
  local (missed-route state is not persisted across restarts).
- **Checkpoints**: Windows orphan-project identity detection still cannot record the volume
  serial/file index on stable `std` (safe direction: no orphan classification on Windows). File
  scoped rollback still accepts a literal relative path rather than full git pathspec/glob syntax;
  nested repo refusal/alias migrations remain as in `CHECKPOINTS_ROLLBACK_PARITY.md`. Gateway
  `/diff session` and slash `/diff` working-tree git modes remain unported; cron ticker housekeeping
  runs once per ticker cycle (the `.last_prune` interval marker gates the git work) rather than on a
  separate 60s timer lane.
