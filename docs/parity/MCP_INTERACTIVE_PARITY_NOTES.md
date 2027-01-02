# MCP interactive OAuth and remaining capabilities — parity notes and gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/mcp/oauth.py`, `tools/mcp/oauth_device.py`, `tools/mcp/oauth_manager.py`,
`tools/mcp/oauth_provider.py`, `tools/mcp/sampling.py`, `tools/mcp/elicitation_form.py`,
`tools/mcp/schema.py`, `tools/mcp/schema_cache.py`, `tools/mcp/health.py`,
`tools/mcp/handlers.py`, `tools/mcp/registration.py`, `hermes_cli/mcp_config.py`,
`hermes_cli/mcp_catalog.py`, `hermes_cli/mcp_security.py`, `tui_gateway/mcp_oauth_sessions.py`,
`tui_gateway/methods_tools.py` and `tests/tools/mcp/*`.

This branch extends the previously merged bounded MCP client core while preserving existing
stdio, Streamable HTTP and legacy HTTP+SSE behavior.

## Implemented

- **Interactive OAuth** (`crates/tools/src/mcp/oauth.rs`):
  - RFC 9728 protected-resource + RFC 8414/OIDC authorization-server metadata discovery with
    injectable `oauth.{authorization_endpoint, token_endpoint, registration_endpoint,
    device_authorization_endpoint}` overrides.
  - Authorization-code + PKCE (S256) browser flow with a bounded loopback HTTP callback listener
    on `127.0.0.1` (configurable `redirect_port`, `redirect_host`, `redirect_uri`), state
    constant-time comparison, RFC 9207 `iss` check when both issuer and `iss` are present,
    queryless/favicon request tolerance, first-terminal-result handling, and an injectable
    authorization prompt hook (CLI prints the URL and only opens a browser for an interactive
    non-SSH TTY unless `HERMES_MCP_NO_BROWSER` is set).
  - RFC 7591 dynamic client registration with `client_secret_post` coercion, cached
    `.client.json` reuse (including its loopback port), config-supplied client identity change
    invalidation, and 403/404 actionable humanized errors.
  - RFC 8628 device authorization flow with `authorization_pending` / `slow_down` polling,
    expiry/deadline bounds, safe error conclusions (`access_denied`, `expired_token`) and
    no credential/error-description disclosure.
  - Persistent token/client/metadata storage under `HERMES_HOME/mcp-tokens` at 0600/0700;
    snapshot/rollback preserves previous state on failed login/reauth; refresh uses persisted
    metadata/client registration, also handles `invalid_client` poisoning of DCR clients;
    `client_secret_basic` supported for pre-registered clients.
- **CLI**: `hermes mcp login <name> [--flow browser|device]`,
  `hermes mcp reauth <name> | --all [--flow ...]`, `hermes mcp logout <name> | --all`.
  Login adopts an unauthenticated HTTP server to `auth: oauth` on success, verifies a token
  landed, best-effort probes tools and reports the authenticated result.
- **Resources/prompts** (`client.rs`, `schema.rs`, `registry.rs`):
  paginated `resources/list`, `resources/read`, `prompts/list`, `prompts/get`; upstream-shaped
  bounded rendering with invisible-metadata stripping; generated utility tools
  (`list_resources`, `read_resource`, `list_prompts`, `get_prompt`) gated on `initialize`
  capabilities and per-server `tools.resources` / `tools.prompts` flags (default on), with
  native-tool collision precedence and read-only trust metadata.
- **Sampling/elicitation** (`interactive.rs`, `client.rs`): injectable async
  `SamplingHandler` / `ElicitationHandler` traits plus closure-backed and scripted helpers,
  safe elicitation policy (`safe_consent_content` mirroring upstream's required-boolean /
  `allow_once` rule, URL-mode decline, URL/credential redaction), fail-closed defaults
  (`-32601` when no handler is configured), client capability advertisement only when a
  handler is injected, bounded payload/response validation and JSON-RPC error mapping.
- **Dynamic list_changed refresh/cache** (`client.rs`, `cache.rs`, `supervisor.rs`): stdio
  notifications relayed through a bounded broadcast channel (`notifications/tools|resources|
  prompts/list_changed`, logs); SEP-2549 `ttlMs`/`cacheScope` capture; persistent
  `HERMES_HOME/cache/mcp_schema_cache.json` (0600, fingerprinted config, TTL expiry,
  `written_at` refresh on TTL rewrites, corrupt-file tolerance, byte-identical rewrite skip).
- **Bounded multi-server supervisor** (`supervisor.rs`): parallel `connect_all` with a
  semaphore concurrency cap, per-server retry policy, notification watcher with atomic
  generation/snapshot refresh + cache write-through, explicit `reconnect` and one automatic
  reconnect retry on transient/closed tool calls, shutdown of all servers.
- **Session wiring** (`session.rs`): CLI chat, gateway turns, RPC turns, scheduled cron jobs,
  dispatched Kanban workers and delegated children offer the tools of configured servers.
  - Selection follows upstream `_merge_mcp_servers`: every enabled server by default, only the
    named ones when the toolset list names any (`<server>` or `mcp-<server>`), none for
    `no_mcp` or an empty list; `agent.disabled_toolsets` overrides. `hermes chat --toolset` is an
    allowlist and accepts `mcp-<server>`.
  - Connections are shared by all turns of a profile in one process and replaced when the
    server's configuration changes or its transport closes.
  - A new connection is awaited for `mcp_single_query_discovery_timeout` (15s), later turns for
    `mcp_discovery_timeout` (1.5s). A slow or failed server is reported once on stderr and never
    fails the turn; a failed one is retried after 60s.
  - Write tools of `trust: untrusted` servers stay blocked: no approval prompt is ported.
- **Security**: existing `mcp_security.rs` validation remains unchanged and still gates CLI
  add/save/doctor; no `unsafe`; tokens/client secrets never echoed in errors.

## Implemented (this extension)

- **OAuth paste/headless fallback and issuer/CIMD/provider quirks** (`oauth.rs`, `mcp_cmd.rs`):
  - `login_authorization_code_with_paste` races the loopback callback listener with an injectable
    paste-redirect callback (`PasteCallbackFn`); accepts a full redirect URL, `?query`, or bare
    `code=...&state=...`, validates state constant-time and issuer, and rolls back on failure. CLI
    browser login wires a stdin paste reader and prints a headless/remote hint when no browser is
    available (`HERMES_MCP_NO_BROWSER`/SSH).
  - Authorization URL building preserves existing endpoint query encoding/fragment, replaces
    single-value generated parameters, preserves distinct `resource` values and deduplicates an
    identical one; Google issuers (`accounts.google.com`) get `access_type=offline` and
    `prompt=consent` without overwriting existing values. Figma remote MCP defaults to
    `client_name: Claude Code`, `scope: mcp:connect`, and `client_secret_post` DCR.
  - Discovery accepts issuer metadata only for the advertised server (RFC 8414 exact match), with
    upstream's narrow exceptions: root trailing-slash equivalence (Otter.ai), origin-issued
    path-scoped metadata served from the exact derived RFC 8414 well-known URL (Strava),
    Entra `{tenantid}` template for `/common/v2.0` and `/organizations/v2.0` (raw or
    percent-encoded), and RFC 9207 redirect `iss` tolerance for Figma's omitted `iss` (only when
    metadata advertises support) and Monday's origin-shaped `iss`. Wrong issuers fail closed.
  - CIMD: `client_metadata_url` / `cimd` config, URL validation (HTTPS, non-root path, no
    userinfo/fragment/dot segments), eligibility checks (no pinned client/secret/name/redirect,
    loopback host, no cached registration/rejection, server metadata advertising support), pinned
    loopback ports directly bound during login, synthetic public client identity, and persisted
    `.cimd-off` rejection marker so a refused document falls back to DCR on retry.
  - Refresh tokens are bound to the granting issuer (`hermes_issuer` in the token file): a changed
    issuer strips the refresh token on disk/memory (keeping an unexpired access token); a legacy
    file adopts the current issuer once; root trailing slashes compare equal.
- **Events and resource subscriptions** (`events.rs`, `client.rs`, `schema.rs`, `registry.rs`, `cache.rs`):
  - Opt-in `mcp_servers.<name>.events: true` generates `list_event_types`, `subscribe_event`,
    `unsubscribe_event` utilities (cached in `utility_tool_rows`); paginated `events/list` capped
    at 20 pages with `truncated` notice.
  - Route/state persistence at `<profile>/webhook_subscriptions.json` and
    `mcp_event_subscriptions.json` (0600, atomic), stable route names, `whsec_` Standard Webhooks
    secrets, `signature: generic` pin on new routes, idempotent resubscribe preserving
    secret/created_at/signature, disabled-route refusal, rollback on subscribe failure, and
    unsubscribe using the granted URL before dropping route+state.
  - `subscribe_event` requires an injected `EventsConsentHandler` (`FnEventsConsent` helper);
    absent consent fails closed as approval-unavailable, declined consent returns the user
    refusal, and instruction/deliver validation runs before consent is asked.
  - `refresh_server_subscriptions` implements the grant-based refresh deadline (80% lifetime,
    capped 60s before expiry, no-expiry grants), terminal refusal cleanup
    (-32024/-32023/-32026/-32602), transient exponential backoff (30s → 1h), and a background
    refresh loop wired into the supervisor when events are enabled (cancelled on shutdown).
  - Resource subscriptions: `McpClient::subscribe_resource`/`unsubscribe_resource`, notification
    relay for `notifications/resources/updated`, and supervisor watcher refresh/generation bump.
- **Supervisor lifecycle and tool cache** (`supervisor.rs`):
  - Injectable `SupervisorTimers` (`SystemSupervisorTimers`, fake test timers), `SupervisorPolicy`,
    and deterministic `run_maintenance(now)` / `next_maintenance_in(now)` returning structured
    `MaintenanceAction`s; optional background task drives the same method through the timer.
  - Keepalive probes (`ping` with `-32601`/timeout fallback to `tools/list` and per-connection
    latch), `session_proven` health proof, stdio `idle_timeout_seconds`/`max_lifetime_seconds`
    recycle into a `Dormant` state with lazy reconnect, parking after reconnect budget exhaustion
    with exponential self-probe backoff (`parked_retry_interval_seconds` → 1h), explicit reconnect
    revival, and a circuit breaker (failure threshold/backoff, open-state fail-fast without
    touching the transport, half-open probe after cooldown).
  - Schema cache fingerprint now includes utility capability flags/events; event utility rows are
    cached alongside tools/resources/prompts.
- **Security breadth** (`tools/src/mcp/security.rs`, moved from the CLI crate):
  - Same validator (IOC scan, wrapper peeling, shell egress/exfil/persistence, remote URL/header/
    transport/auth/oauth shape checks) now lives in `hermes-tools::mcp::security` and is used by
    CLI add/config/doctor and enforced at MCP config load time via
    `validate_suspicious_mcp_server_entry` (suspicious entries are skipped with a warning before
    they can spawn; remote shape errors remain connect-time failures).

## Implemented (catalog/presets, OAuth lifecycle/quarantine, protocol seams and RPC wiring)

- **Presets and optional-MCP catalog** (`tools/src/mcp/catalog.rs`, `cli/src/mcp_cmd.rs`,
  `cli/src/main.rs`, `tools/src/connections.rs`):
  - Built-in `codex` preset (`codex mcp-server`), `hermes mcp presets [--json]`, `hermes mcp add
    --preset <name>` (preset only fills transport when `--url`/`--command` are omitted; unknown
    presets fail before probing).
  - `hermes mcp catalog [--json]` and `hermes mcp install <identifier> [--env KEY=VALUE]` read
    validated `manifest.yaml` entries from `HERMES_OPTIONAL_MCPS` or a checkout `optional-mcps/`
    directory: manifest_version 1, stdio/http transports, auth `none|api_key|oauth`, env specs,
    HTTP api_key `MCP_<NAME>_API_KEY` declaration contract, OAuth pre-registered block allowlist
    plus declared `${VAR}` reference checks, `tools.default_enabled/default_excluded`, connector
    slug and git install-block parsing; future/invalid manifests are skipped with diagnostics.
  - Install keeps secret values out of `config.yaml` (`--env` secrets go to the profile `.env` and
    config keeps `${VAR}`; non-secret values are inlined), preserves a prior user `tools` filter
    on reinstall, and validates suspicious entries (git-bootstrap installs are handled by the
    `CatalogInstallSeam` slice below). The model-facing
    `manage_connections` MCP `install` action now resolves and writes catalog entries with the same
    env boundary (missing required vars fail closed).
- **Persistent OAuth refresh fence and quarantine** (`tools/src/mcp/oauth.rs`):
  - Cross-process advisory refresh fence at `<profile>/mcp-tokens/<name>.refresh.lock`
    (`create_new`, 0600, stale after 120s via timestamp content/mtime) held across token POST and
    persistence. While fenced, a peer-rotated token on disk is reloaded/adopted; stale fences are
    reclaimed; successful refresh/logout/remove release or delete the fence.
  - Terminal refresh rejections (`invalid_grant`, `invalid_token`, `invalid_client`,
    `unauthorized_client`, `access_denied`) move the token file into
    `<name>.quarantine.json` (0600, sanitized reason + original token), remove the active token,
    poison DCR registration on `invalid_client`, and return a bounded "quarantined; run login"
    error without credential/body leakage. Subsequent calls fail closed without hitting the token
    endpoint; `save_tokens` (successful login/refresh) clears quarantine; logout/remove delete it.
- **Session-backed OAuth flows and RPC wiring** (`tools/src/mcp/oauth_session.rs`,
  `rpc/src/mcp.rs`, `rpc/src/server.rs`):
  - `OAuthFlowRegistry` with 900s TTL, 12 pending-flow cap, per-`(profile, server)` duplicate
    exclusion, `start_flow`/`poll_flow`/`cancel_flow`/`deliver_callback_flow`, profile+server
    ownership checks, loopback-only `client_redirect_uri` validation, snapshot rollback on
    cancel/failure, in-flight task abort, and replay rejection. Server-hosted loopback flows use
    the existing listener; client-owned callback flows skip binding and relay through the paste
    seam with the same constant-time state/issuer validation.
  - RPC methods `mcp.catalog`, `mcp.servers.list` (safe summary fields, redacted URLs, OAuth token
    and quarantine presence), `mcp.servers.oauth.start`, `.poll`, `.cancel`, `.callback`, with
    unknown-param validation and bounded error codes.
- **Client protocol seams** (`tools/src/mcp/protocol.rs`, `tools/src/mcp/client.rs`):
  - `FrameTransport` byte-frame trait, unified stdio transport, and `InMemoryTransport` +
    `InMemoryServer` fake-server pair; `McpClient::connect_with_transport` runs the full
    initialize/ping/notification/server-request/shutdown lifecycle without a child process.
  - Session introspection (`is_initialized`, `protocol_version`, `capabilities`, `server_info`),
    injectable `ServerRequestHandler` fallback for non-sampling/elicitation server requests
    (unknown methods still fail closed with `-32601`), and shared incoming-frame handling for
    notifications, pending responses, sampling/elicitation and custom requests.
- **CLI OAuth add flow** (`cli/src/mcp_cmd.rs`): `hermes mcp add --auth oauth` runs the browser
  PKCE/DCR/login dance with the stdin paste fallback (when no cached token exists) before probing
  and saving; cached tokens skip re-login.

## Implemented (session host integration and bounded model sampling)

- **Model-backed sampling** (`tools/src/mcp/sampling.rs`, `tools/src/mcp/audit.rs`,
  `providers/src/auxiliary_client.rs`, `runtime/src/lib.rs`):
  - `AuxiliaryTaskClient::complete_chat` resolves the profile `auxiliary.mcp` route (falling back
    to the main model route), forwards messages, optional system prompt, tool definitions, model
    override (config > server hint > default), temperature, `max_tokens` output cap and timeout,
    preserves tool-call/text/truncation replies with usage, and records auxiliary `mcp` usage.
  - `ChatModel` applies per-request output caps across Chat Completions, Anthropic Messages,
    Responses (and Bedrock/Gemini recovery), so the sampling `max_tokens_cap` is enforced on the
    wire. `complete_model_reply` preserves structured `ModelReply` tool calls.
  - `ModelSamplingHandler` ports upstream `tools/mcp/sampling.py`: sliding-window per-minute rate
    limit, per-server config (`sampling.enabled`, `max_rpm`, `timeout`, `max_tokens_cap`,
    `max_tool_rounds`, `expose_client_tools`, `model`, `allowed_models`, `log_level`), model hint
    routing and allowed-model gate, MCP message/tool conversion (including `tool_use` and
    `tool_result` round trips), bounded tool-use rounds (0 disables), sanitized/redacted errors,
    cancellation/timeout, metrics, and best-effort redacted one-line audit events in
    `<profile>/logs/agent.log` (prompts/arguments/values never audited).
  - `sampling: {tools: {}}` capability is opt-in via `expose_client_tools` (strict servers reject
    unknown sub-capabilities); default capability is `{}`.
- **Elicitation forms and surfaces** (`tools/src/mcp/elicitation_form.rs`,
  `tools/src/mcp/interactive_session.rs`):
  - `ask_form`/`parse_form`/`coerce_answer` port upstream `tools/mcp/elicitation_form.py` on top of
    `ClarifyPrompt`: schema-ordered fields in batches of 5, at most 2 re-asks, typed coercion for
    string/integer/number/boolean/enum/multi-select with bounds/format validation, blank-skip
    defaults and decline when nothing was answered.
  - `SessionElicitationHandler` routes form elicitation through clarify when bound, else a binary
    approval using safe consent content (`safe_consent_content`), else the host registry, else
    fail-closed decline; URL mode declines without prompting. Timeouts return cancel/decline,
    metrics count accepted/declined/cancelled/errors, and audit lines are bounded/redacted.
  - `SessionSamplingHandler` wraps the model handler and falls back to `HostSamplingHandler` when
    the profile has no resolvable model route, with the configured timeout and cancellation.
- **Real session wiring** (`tools/src/mcp/session.rs`, `tools/src/mcp/registry.rs`,
  `tools/src/dispatcher.rs`, `cli/src/{main,interactive}.rs`, `rpc/src/{backend,server}.rs`,
  `gateway/src/api_server/mod.rs`, `tui/src/{protocol,app}.rs`):
  - Shared per-profile MCP connections now build `SessionSamplingHandler`/
    `SessionElicitationHandler` and a per-connection `CallContextSlot`; each returned `McpTool`
    binds the active session's `SessionInteractiveContext` (session id, clarify/approval/progress
    hooks, cancellation, optional host registry).
  - CLI interactive chat binds stdin clarify/approval/progress handlers and session id; one-shot
    chat binds session id (sampling model route works; no clarify surface declines elicitation).
  - RPC `ProfileBackend` shares `RpcServer::mcp_host()` with the session context, routes
    elicitation to `clarify`/`approval` server requests (TUI cards) when a client advertises
    `server_requests`, otherwise falls back to the host registry (`mcp.interactive.*`), and emits
    `mcp.progress` events from MCP progress notifications. Tool approval delegates MCP/plugin
    tools to the inner tool set (fixing streaming/InteractiveTools blocking MCP calls).
  - Gateway turns bind clarify/approval surfaces (streaming `clarify.request`/`approval.request`
    SSE transport and messaging surfaces) plus streaming `hermes.mcp.progress` events; MCP tools
    now reach the inner approval gate in streaming turns too.
  - MCP tool calls request a `_meta.progressToken` when the context has a progress hook, forward
    turn cancellation, send `notifications/cancelled` on timeout/cancel even when the runtime's
    `select!` drops the outer tool future, and audit/redact errors; TUI parses `mcp.progress` into
    a bounded notice and renders MCP form questions through the existing clarify card.
  - `mcp_servers.<name>.sampling` / `.elicitation` parsing supports nested config, env
    interpolation, defaults and bounds (`enabled` defaults true; URL mode unsupported).
- Tests: `crates/tools/tests/mcp_transport_depth.rs` (context-bound progress/cancel on dropped
  tool future), `crates/tools/tests/mcp_sessions.rs` (capability advertise/disable),
  `crates/tools/src/mcp/{tests,sampling}.rs` (config parsing, audit redaction),
  `crates/providers/src/auxiliary_client.rs` (loopback `complete_chat` tool calls/caps/timeout/
  usage), `crates/rpc/tests/server_requests.rs` (RPC session clarify request, host-registry
  fallback for sampling/elicitation, loopback auxiliary model tool-use + usage),
  `crates/cli/tests/mcp_sessions.rs` (CLI sampling tool-use against loopback model, interactive
  stdin elicitation redaction), `crates/cli/tests/gateway_tools.rs` (gateway SSE progress +
  clarify + tool-use polling), `crates/tui/tests/{app_tests,loopback}.rs` (MCP clarify card and
  progress notice, real RPC+TUI elicitation round trip).

## Tests added

- `crates/tools/tests/mcp_oauth_flow.rs` — local loopback fake authorization server:
  discovery, DCR, PKCE S256 verification, loopback callback redirect, persisted token/client/
  metadata permissions and refresh via persisted registration; state-mismatch rollback;
  device pending→success and denied-grant preservation; explicit injected endpoints.
- `crates/tools/tests/mcp_capabilities.rs` — fake stdio server: resources/prompts utility
  gating/dispatch/rendering, injected sampling/elicitation + fail-closed defaults,
  list_changed refresh + schema cache + TTL/scope, bounded multi-server connect/reconnect/
  shutdown, supervisor resources/prompts discovery.
- `crates/cli/tests/mcp_oauth_cli.rs` — CLI device login, reauth single/all, logout state
  removal and unknown-server failure.
- Unit tests in `oauth.rs`/`cache.rs`/`interactive.rs`.

- `crates/tools/tests/mcp_sessions.rs`, `crates/cli/tests/mcp_sessions.rs`,
  `crates/rpc/tests/server_requests.rs` and `crates/cli/tests/kanban_cli.rs` — session wiring
  through the real binary and RPC server, connection reuse, allowlists and bounded waits.

- `crates/tools/tests/mcp_breadth.rs` — paste-redirect OAuth login + bad-state rollback + issuer
  metadata rejection, issuer-bound refresh strip/refresh, events opt-in tools, consent fail-closed,
  route/state 0600 persistence/idempotence/disabled-route handling, pagination cap, refresh
  force/skip/terminal-refusal/transient backoff, resource subscribe + updated notifications,
  supervisor keepalive/fallback/failure, idle recycle/lazy revive, circuit breaker half-open,
  parking/probe/revive with injectable fake timers.
- `crates/cli/tests/mcp_oauth_paste_cli.rs` — real CLI subprocess headless browser login via a
  pasted redirect URL against a loopback fake authorization/MCP server, plus `hermes mcp add
  --auth oauth` running the login/paste/probe flow.
- `crates/tools/tests/mcp_oauth_lifecycle.rs` — loopback token endpoint: terminal refresh
  quarantine (0600 record, no secret leak, fail-closed second call, login clears), DCR
  `invalid_client` poisoning, refresh fence busy/stale/peer-reload paths.
- `crates/tools/tests/mcp_oauth_session.rs` — session registry client-callback relay, ownership
  checks, cancel/restart, cap/duplicate limits, replay rejection, loopback callback flow, failed
  state validation restoring state.
- `crates/tools/tests/mcp_protocol.rs` — in-memory fake transport session lifecycle, sampling/
  elicitation/custom server requests, notification broadcast, fail-closed unknown methods, close
  propagation and idempotent shutdown.
- `crates/cli/tests/mcp_catalog_cli.rs` — presets/catalog JSON + diagnostics, manifest install,
  secret `.env` boundary, prior tools preservation, git/unknown refusals, quarantine logout,
  `--preset codex` transport fill.
- `crates/rpc/tests/mcp_rpc.rs` — catalog/list summaries with redaction, OAuth start/poll/
  callback/cancel over RPC with loopback fake auth server and persisted tokens.
- Unit tests in `catalog.rs` (manifest validation/config building/presets), `connections.rs`
  (catalog install env boundary), `oauth_session.rs` (loopback redirect validation), and existing
  MCP capability/client/HTTP/CLI suites remain green.

## Implemented (remote sampling/elicitation transport depth, host seam and protocol negotiation)

- **Remote server-initiated requests and transport lifecycle** (`tools/src/mcp/transport.rs`,
  `tools/src/mcp/inbound.rs`, `tools/src/mcp/client.rs`):
  - Shared incoming JSON-RPC dispatcher (`InboundDispatcher`) used by stdio/in-memory frames and
    both remote transports. Server-initiated sampling/elicitation/roots/custom requests are routed
    through the injected `ClientOptions` handlers and answered through transport-specific
    `ReplySink`s; unknown request methods fail closed with `-32601` on every transport.
  - Streamable HTTP opens the optional server→client GET SSE stream after `initialize`
    (stops cleanly on `405`), dispatches server requests/notifications from GET streams and from
    POST JSON/SSE responses, tracks SSE `id` events for `Last-Event-ID` resume with bounded
    reconnect attempts, updates the `MCP-Protocol-Version` header after negotiation, and keeps
    one transparent OAuth refresh retry on `401/403`.
  - Legacy HTTP+SSE reconnects the GET stream with `Last-Event-ID`, updates the POST message
    endpoint from each replayed `endpoint` event while in-flight requests remain pending, routes
    server requests/notifications arriving on the stream, and transparently refreshes OAuth and
    retries the POST (`401/403` once) with bounded failure.
  - Progress/cancellation handling: `request_with_progress`/`call_tool_with_progress` add
    `_meta.progressToken`; incoming `notifications/progress` updates reach an injected
    `ProgressHandler` (redacted/bounded message) and all notifications are broadcast. Timed-out
    requests send best-effort `notifications/cancelled` (`requestId` + reason); incoming
    `notifications/cancelled` is parsed/broadcast without failing the reader.
  - Roots: `McpRoot`/`RootsProvider` advertise `roots: {listChanged: true}` only when configured,
    answer `roots/list` with validated `file://` roots (32-root cap; malformed schemes/credentials/
    query/fragment rejected; no provider fails closed `-32601`), and
    `notify_roots_list_changed` sends `notifications/roots/list_changed`.
- **Protocol version negotiation** (`tools/src/mcp/protocol.rs`, `client.rs`):
  - `ProtocolMode` maps `protocol: auto|legacy|stateless` (unknown -> auto).
  - `auto` runs `initialize` first and retries via `server/discover` only on JSON-RPC `-32022`,
    method-not-found or textual modern-only rejection; an `initialize` wire result naming an
    unsupported version probes `server/discover` and, if that fails, completes pinned to the
    offered `2025-03-26` (upstream #113359). `legacy` never probes discover; `stateless` probes
    discover first and falls back to `initialize` on non-auth/non-timeout errors. Negotiated
    versions (`2024-11-05`, `2025-03-26`, `2025-06-18`, or stateless `2026-07-28`) update
    `InitializeResult` and subsequent remote headers (explicit header override wins).
- **Content/sampling validation and result shaping** (`tools/src/mcp/content.rs`,
  `tools/src/mcp/interactive.rs`):
  - Image/audio blocks validate `image/*`/`audio/*` MIME, base64 decoding and the 50 MiB decoded /
    pre-decode base64 caps; malformed or oversized blocks render bounded rejection notices and
    valid media reports MIME/base64/decoded sizes without echoing media bytes. Embedded
    resource blobs use the same pre-decode/decoded cap and explicit decode-failure notices.
  - `validate_sampling_response` and `SamplingResponse::from_json` validate role, bounded model/
    stopReason, text/image/audio/`tool_use` block shapes, media validation and frame bounds;
    `ElicitationResponse::from_value` rejects accept-without-content and decline/cancel-with-
    content; elicitation acceptance validates required fields and top-level JSON types/enums
    against `requestedSchema`; URL-mode acceptance is rejected fail-closed.
- **Host registry and RPC/UI seam** (`tools/src/mcp/host.rs`, `rpc/src/mcp.rs`,
  `rpc/src/server.rs`):
  - `HostInteractiveRegistry` queues up to 32 pending sampling/elicitation requests with
    `wait_for_pending`, bounded/sanitized snapshots, validated `respond` (bad answers keep the
    request pending for retry), `cancel` and RAII abandonment on timeout/withdraw. Injectable
    `HostSamplingHandler`/`HostElicitationHandler` plug into `ClientOptions`.
  - RPC methods `mcp.interactive.pending` (optional `server` filter), `mcp.interactive.respond`
    and `mcp.interactive.cancel` expose the shared `RpcServer::mcp_host()` registry; unknown
    params fail with the standard 4000 validation error and unknown/invalid answers with 4001.

- Tests: `crates/tools/tests/mcp_transport_depth.rs` covers Streamable HTTP GET SSE
  sampling/elicitation/unknown-method replies and negotiated header propagation, legacy SSE
  `Last-Event-ID` resume + OAuth refresh + SSE server requests, auto/stateless/legacy protocol
  negotiation + echoed-version pinning, progress/cancellation/roots over an in-memory transport,
  host-handler integration, media/sampling validation and a Streamable HTTP mid-session 401
  refresh/fail-closed test; `crates/rpc/tests/mcp_interactive_rpc.rs`
  covers the RPC pending/respond/cancel/error seam; unit tests live in `host.rs`.

## Implemented (lazy schema-cache startup, MCP lifecycle surfaces, dashboard OAuth callbacks and supervisor cooldown)

- **Lazy schema-cache startup** (`tools/src/mcp/lazy.rs`, `config.rs`, `registry.rs`, `session.rs`):
  - `mcp_servers.<name>.lazy: true` registers filtered cached tools and generated
    resource/prompt/event utility tools from `HERMES_HOME/cache/mcp_schema_cache.json` without
    spawning a child or connecting; a missing/stale/corrupt cache entry falls back to eager
    discovery. Cached schemas pass through the same adaptation/sanitization/built-in collision
    filtering as live discovery, utility rows are limited to known handler keys allowed by the
    current config, and cached `trust`/read-only metadata keeps untrusted write approval gates.
  - `LazyMcpServer` connects single-flight on the first native/utility call (reusing the live
    client afterwards, replacing a closed client, and reaping it on `shutdown_sessions`), with the
    session's sampling/elicitation/progress/call-context options attached.
- **Shared lifecycle/probe surface** (`tools/src/mcp/manage.rs`, `cli/src/mcp_cmd.rs`, `rpc/src/mcp.rs`):
  - `manage` owns safe server summaries (redacted URLs, args/env key names, quarantine/token
    presence), validated add from explicit config/catalog id/built-in preset (`4090` duplicate,
    `4063` config/preset, `4001` suspicious), `.env`-backed `set_api_key` (Bearer normalization,
    stdio env references), enable toggle, whole-map replace, remove, cached runtime status, and the
    bounded live probe with per-tool schema size estimates.
  - `hermes mcp test` now reports advertised resources (URIs/names, bounded to 10) and prompts in
    addition to tools; the probe honors `tools.resources`/`tools.prompts` and `initialize`
    capability gates.
  - RPC adds `mcp.servers.add`, `mcp.servers.set_api_key`, `mcp.servers.test`,
    `mcp.servers.remove` and `mcp.servers.status` (cached session/lazy state, no spawn, credential
    safe) with upstream error codes and ok/false test envelopes (OAuth token presence check).
  - Config manifests parse and validate the additive `suggest` block (`keywords`/`hosts`
    normalized lowercase, bounded `applications` labels, at most 6 single-line `examples`,
    `requires_app` requiring applications); it is exposed in CLI/RPC catalog JSON.
- **Dashboard MCP OAuth callback seam** (`tools/src/mcp/oauth_session.rs`,
  `gateway/src/api_server/dashboard/mcp_oauth.rs`):
  - `OAuthFlowRegistry::start_dashboard_flow` accepts a validated public dashboard callback URI
    without binding loopback; `snapshot_flow_by_id` emits upstream status names
    (`starting`/`authorization_required`/`approved`/`error`); `cancel_flow_by_id` scopes by profile;
    `deliver_browser_callback` matches pending flow state in constant time, rejects wrong-state,
    replay, and code-less callbacks, and relays through the existing paste seam.
  - Dashboard routes `POST /api/mcp/servers/{name}/auth`, `GET/DELETE /api/mcp/oauth/flows/{flow_id}`
    and the public `GET /api/mcp/oauth/callback/{server_name}` (dashboard auth gates start/status/
    cancel; callback returns upstream HTML status codes; pending flow cap/duplicate rejection apply).
  - DCR refusal humanizers now distinguish 404 (no RFC 7591 registration, Google hosted MCP
    wording), Figma 403 (exact `client_name` quirk), and generic 403 pre-approved clients without
    echoing response bodies.
- **Supervisor hardening** (`tools/src/mcp/supervisor.rs`):
  - Per-server connect retry cooldown (`SupervisorPolicy::connect_retry_base/max`, defaults
    30s→600s geometric) armed on `connect`/`connect_all` failure and skipped without spawning;
    cleared on success/explicit `reset_connect_cooldown`/`reconnect` with `connect_failures` and
    `connect_cooldown_remaining` observability.
  - Parked self-probes consult the profile's current `config.yaml` and return
    `MaintenanceAction::ConfigDisabled` without reconnecting when the server was disabled/removed.
  - `reconnect_all(max_concurrent)`, `snapshots()` read model, and `remove_server` seams with
    failure isolation.
- **Tests**:
  - `crates/tools/tests/mcp_lazy.rs` (no-spawn cached registration, first-call connect,
    utility-triggered connect, stale/corrupt cache eager fallback).
  - `crates/tools/tests/mcp_supervisor_depth.rs` (connect cooldown isolation/doubling/reset,
    reconnect_all/snapshots/remove_server, parked config-disable gate).
  - `crates/rpc/tests/mcp_lifecycle_rpc.rs` (add/preset/duplicate/invalid, set_api_key env boundary,
    test tools+resources+prompts and ok:false failures, status shape, remove, unknown params).
  - `crates/cli/tests/mcp_probe_depth.rs` (CLI probe resources/prompts output, catalog suggest JSON,
    bad suggest diagnostics, unknown preset failure).
  - `crates/gateway/src/api_server/dashboard/mcp_tests.rs` (dashboard OAuth start/PKCE/DCR, public
    callback state mismatch/success/error/replay, poll/cancel, auth gate and validation errors).
  - Unit tests in `lazy.rs`, `manage.rs`, `catalog.rs`, `oauth.rs`, `oauth_session.rs`.

## Implemented (live refresh, URL-mode elicitation, TUI host cards and cron tick tools)

- **Live `tools/list_changed` session refresh** (`tools/src/mcp/{session,registry}.rs`,
  `tools/src/dispatcher.rs`, `cli/src/{main,interactive}.rs`):
  - Shared per-profile session slots now keep a notification watcher on the live connection.
    `notifications/tools/list_changed` re-fetches `tools/list`, rebuilds adapted native + utility
    tools with the same deterministic registry names and atomically swaps them through the
    `watch` channel state (no reconnect; schema cache write-through refreshed). Failed refresh
    keeps the last known-good tool set.
  - `McpServerConnection::refresh_tools` reuses the same adaptation helpers; `Tools::replace_mcp_tools`
    swaps detached MCP tools while preserving built-in/plugin name ownership and pinned wire
    definitions. Interactive CLI sessions re-poll shared connections before each turn, update
    the model tool array when definitions change, and pick up servers still connecting at startup.
- **URL-mode elicitation** (`tools/src/mcp/url_elicitation.rs`, `interactive.rs`,
  `interactive_session.rs`, `client.rs`, `inbound.rs`, `config.rs`):
  - Opt-in `mcp_servers.<name>.elicitation.url: true` attaches `SystemBrowserOpener` (interactive
    non-SSH non-`HERMES_MCP_NO_BROWSER` TTY only; direct argument, no shell) and advertises
    `elicitation: {form: {}, url: {}}`; default capability stays `{}`/form-only.
  - Injectable `BrowserOpener` seam + `FnBrowserOpener`/`SystemBrowserOpener`; URL validation
    requires absolute `http(s)`, host, no credentials/control chars and a 2048-char cap.
    `SessionElicitationHandler` requires an approval surface (full URL + target host shown for
    consent) or an opener that presents consent itself, declines fail-closed on invalid/missing
    ids/URLs, denial, timeout, unavailable browser, or missing consent, and returns `accept` with
    `content` omitted (MCP 2025-11-25 URL mode).
  - `ClientOptions` capability advertisement now uses `ElicitationHandler::elicitation_capability`;
    URL requests received without the declared capability or unknown modes fail with `-32602`.
    `notifications/elicitation/complete` is parsed by `InboundDispatcher` and forwarded to the
    active handler (`on_elicitation_complete`); `UrlElicitationTracker` correlates ids, ignores
    unknown/already-completed ids, caps pending/completed state, and provides a bounded wait loop
    (`wait_for_url_completion`) that expires pending entries on timeout. Accepted URL flows spawn
    a bounded completion watcher that audits `completed`/`timeout` without logging URLs/secrets;
    accepted/declined audit lines contain only host/outcome and redact credentials.
- **Host sampling polish** (`tools/src/mcp/host.rs`, `interactive_session.rs`, `sampling.rs`):
  - `HostSamplingHandler` gains configurable timeout/rate-limit (sliding-window per-minute with
    injectable clock), `HostSamplingMetrics` counters (requests/errors/rate_limited/timeouts/
    cancelled), bounded/redacted audit lines via `append_interactive_audit` (no prompts/answers),
    and timeout-safe pending abandonment. `HostInteractiveRegistry::metrics()` exposes
    pending/enqueued/sampling/elicitation/responded/cancelled/abandoned/invalid counters.
  - Session host fallback passes configured timeout/max_rpm; unavailable auxiliary model errors
    no longer increment model sampling error counters/audit before a successful host fallback.
- **TUI host-registry pending cards** (`tui/src/mcp_interactive.rs`, `app.rs`, `ui.rs`, `main.rs`):
  - The TUI polls `mcp.interactive.pending` on its bounded ticker (single in-flight request,
    disabled after unknown-method), merges direct host cards with server-request prompts, and
    renders bounded RPC-sourced sampling/elicitation cards. Safe form elicitation cards accept
    only `{}`/boolean/`allow_once` consent content; free-form/URL cards and sampling cards offer
    decline/cancel; actions call `mcp.interactive.respond`/`mcp.interactive.cancel`; stale cards
    disappear on the next poll or disconnect.
- **One-off cron tick MCP toolset merge** (`cli/src/cron_tick.rs`, `cron_scheduler.rs`):
  - `hermes cron tick` and `hermes cron run` resolve `platform_toolsets.cron` through the shared
    upstream `_merge_mcp_into_per_job_toolsets` rules (`no_mcp`/explicit naming/empty list),
    layer configured MCP tools onto the prompt-only tool set with warnings isolated, and fail
    closed on unreadable `platform_toolsets.cron`.

## Tests added (this extension)

- `crates/tools/tests/mcp_followups.rs` — in-memory fake server URL-mode accept omits `content`,
  full URL/host consent prompt, opener seam, `notifications/elicitation/complete` completion
  wait, unknown id ignore, redacted audit, and fail-closed invalid/missing/denied/missing-consent
  paths.
- `crates/tools/tests/mcp_sessions.rs` — live `list_changed` refresh over the stdio fake server
  (no reconnect, stable names, new tool definition, `Tools::replace_mcp_tools`), opt-in URL
  capability config; `crates/cli/tests/mcp_sessions.rs` — interactive CLI refresh across turns,
  and one-off `cron tick` MCP merge with `mcp-fake`/`no_mcp`/empty cron toolset gates.
- `crates/tools/src/mcp/url_elicitation.rs` unit tests, host sampling rate-limit/timeout/audit/
  metrics unit tests in `host.rs`, config `elicitation.url` parsing assertions in `mcp/tests.rs`.
- `crates/tui/tests/app_tests.rs` — direct pending poll/render/accept/decline/cancel, stale card
  sync and unsupported-method polling disable; `crates/tui/src/mcp_interactive.rs` unit tests.

## Implemented (durable OAuth flow records, automatic URL-elicitation retry, terminated notices)

- **Durable OAuth flow records with injectable storage** (`tools/src/mcp/oauth_flow_store.rs`,
  `tools/src/mcp/oauth_session.rs`):
  - New `OAuthFlowStore` trait (`save`/`load`/`remove`) with `MemoryOAuthFlowStore` for tests and
    embedders and the default `FileOAuthFlowStore` (`<profile>/mcp-oauth-flows/<flow>.json`,
    0600 files in a 0700 directory on Unix, atomic writes, corrupt/invalid records skipped).
  - `OAuthFlowRecord` snapshots are bounded/validated (flow id/server/status/authorization URL/
    error length, finite timestamps) and store no PKCE verifier, callback code or token bytes.
  - `OAuthFlowRegistry::with_store` / `with_limits_and_store` inject storage; create/progress/
    cancel/completion/GC/Drop mirror snapshots. A fresh registry hydrates persisted records once
    per profile: terminal `approved`/`error` snapshots remain pollable until TTL while tokens stay
    in `TokenStorage`; a pre-restart `pending` record fails closed as interrupted with its old
    authorization URL dropped, so browser/paste callbacks can never resume dead state. Expired
    records are removed from memory and storage.
- **Automatic `-32042 URLElicitationRequiredError` retry** (`tools/src/mcp/elicitation_retry.rs`,
  `client.rs`, `interactive.rs`, `interactive_session.rs`):
  - `request`/progress/tool-call paths detect JSON-RPC `-32042`, validate a bounded
    `data.elicitations` payload (at most 8 URL-mode requests, unique safe ids, validated
    `http(s)` URLs, sanitized messages), present each through the injected `ElicitationHandler`
    (capability must advertise `url`; consent stays with the handler), wait for
    `notifications/elicitation/complete` through a new `ElicitationHandler::wait_for_url_completion`
    seam (Session handler uses its `UrlElicitationTracker`), and retry with the original
    params/progress token at most 3 times. Malformed data, missing/URL-incapable handlers,
    declined/cancelled consent, completion timeout, cancellation and retry exhaustion fail closed
    with sanitized errors; raw error data/URLs are dropped from surfaced errors.
- **MCP event terminated notice delivery** (`gateway/src/webhook.rs`):
  - When a subscribed MCP event route receives a signed `terminated` control envelope, the route
    and `mcp_event_subscriptions.json` entry are removed as before, and non-`log` destinations now
    receive upstream's bounded, credential-redacted notice (`deliver_extra` honored, delivery
    receipt recorded) without starting an agent run.

### Tests added (durable flow snapshots, URL-required retry, terminated notices)

- `crates/tools/tests/mcp_oauth_session.rs` — memory/file flow-store persistence across registry
  restarts, interrupted pending fail-closed hydration, approved snapshot/tokens survival, private
  file permissions and corrupt-file tolerance.
- `crates/tools/tests/mcp_url_retry.rs` — progress-call `-32042` acceptance retry with preserved
  params/progress token, decline/missing-capability fail-closed, malformed payload rejection,
  retry bound and completion timeout; unit tests in `oauth_flow_store.rs` / `elicitation_retry.rs`.
- `crates/gateway/src/webhook/tests.rs` — terminated control envelope notice delivery, redaction,
  delivery receipt and route/state removal.

## Implemented (cross-profile shared connections, event refresh lifecycle and control envelopes)

- **Cross-profile shared HTTP connections and identities** (`tools/src/mcp/identity.rs`,
  `session.rs`, `registry.rs`, `config.rs`):
  - `connection_identity(name, config)` hashes the resolved connection inputs only (route,
    tool filter, env/headers, auth type, client certificates, TLS/proxy policy, protocol;
    excludes consuming-profile `trust`/sampling/elicitation/utility/timeout policy and
    `hermes_home`) and never exposes secrets. `adoption_identity` refuses OAuth (tokens live in
    the owner profile's store) and stdio (children pinned to the owner profile's home) and
    returns `None` for unconnectable entries.
  - `mcp_servers.<name>.identity_header` (`{name, value | value_from: static|profile}`) is
    resolved per profile at config load, explicit headers of the same name (any casing) win,
    invalid/stdio entries warn and are ignored, and the resolved header participates in the
    connection identity (two profiles using `value_from: profile` get distinct connections).
  - Session connections remain keyed by owning profile. A profile with the same resolved
    identity adopts another profile's live non-OAuth HTTP connection instead of spawning a
    second one, rebuilding its tools from the shared connection snapshot with its own tool
    filter, utility flags and trust gate. Live `tools/list_changed` refreshes update the shared
    snapshot; owner pruning/shutdown affects only that owner's connections and watchers.
  - `AdoptionGuard` publishes the owner's identity digest in a shared cell (cleared while
    reconnecting/failed/removed). Every adopted tool re-checks the admitted digest before
    dispatch and returns the upstream-style `NOT run` refusal when the owner reconnects with
    other credentials; the adopter then opens its own connection on the next session refresh.
    Cached status surfaces report adopted connections as `connected` with the adopter's tool
    count.
- **MCP event subscription lifecycle edges** (`tools/src/mcp/events.rs`):
  - `store_grant` now requires the route (with an `mcp_event` object) to still exist under the
    event-store lock, matching upstream `_mutate_state(route_must_exist=...)`. A route removed
    by unsubscribe while `events/subscribe` is in flight never gets durable grant state; both
    `subscribe_event` and refresh passes release the just-granted subscription with
    `events/unsubscribe` using the stored event contract and URL, and refresh failures/next-due
    state stay clean.
  - Refresh passes re-read the route right before subscribing so an unsubscribe that won while
    waiting is not undone. A bounded per-`(profile home, server)` waker registry wakes sleeping
    refresh loops immediately after a successful `subscribe_event` (and unregisters on task
    drop), so a new subscription's due refresh is not delayed by the loop's up-to-1h sleep.
- **Webhook MCP control envelopes** (`gateway/src/webhook.rs`):
  - Any top-level `type` on an MCP event route is treated as a control envelope, including
    non-string values (acknowledged with `{"status":"ignored","type":null}`) and unknown future
    types (`{"status":"ignored","type":"<type>"}`), so neither can start an agent run; the
    verification challenge length bound remains enforced.

### Tests added (cross-profile adoption, events and control edges)

- `crates/tools/tests/mcp_adoption.rs` — loopback Streamable HTTP server: matching profiles
  adopt one connection (no second initialize) and share its client; changed owner identity
  refuses the adopted tool with `NOT run` and the adopter reconnects itself; differing headers,
  `identity_header: profile`, trust gates, cached adopted status, and `identity_header` config
  parsing (static/profile/invalid/stdio/explicit header precedence).
- `crates/tools/tests/mcp_events_depth.rs` — in-memory fake server: route removed during
  `events/subscribe` releases the grant and persists no state (both direct subscribe and
  refresh pass); `crates/tools/src/mcp/events.rs` unit test covers a new due subscription
  waking a sleeping refresh loop.
- `crates/gateway/src/webhook/tests.rs` — unknown and non-string MCP control envelopes return
  `ignored` without admission, and overlong verification challenges are rejected.

## Implemented (cross-process OAuth flow leases, resource subscriptions, blob cache, supervisor push/ownership)

- **Cross-process OAuth flow leases** (`tools/src/mcp/oauth_lease.rs`, `oauth_session.rs`, `oauth.rs`, `cli/src/mcp_cmd.rs`):
  - Injectable `OAuthFlowLeaseStore` (`FileOAuthFlowLeaseStore` default, `MemoryOAuthFlowLeaseStore`
    for tests) with bounded validated lease records (`owner`, server, pid, timestamps),
    exclusive `create_new` `0600` lease files under `<profile>/mcp-oauth-flows/leases/`
    (0700 directories), stale/corrupt/expired reclaim, owner-checked release, and idempotent
    RAII `FlowLeaseGuard`. `OAuthFlowRegistry` acquires the lease alongside the in-memory
    pending checks, releases it on task completion/error, cancel, GC, abort and Drop, and
    exposes `active_flow_lease(profile, server)`. `with_limits_store_and_leases` injects both
    flow-record and lease stores; two registry instances over one profile/server now fail
    closed with "already in progress" across processes/instances.
  - New public `humanize_oauth_error(server_name, server_url, message)` adds bounded actionable
    guidance (preserving the original error text and OAuth error code) for token endpoint
    `invalid_client` (including Figma's client-name rule), `invalid_grant`, `invalid_scope`,
    `unauthorized_client`, `unsupported_grant_type`, `access_denied`, device `expired_token`,
    and registration `invalid_redirect_uri`/`invalid_client_metadata`/missing `client_id`;
    already-actionable DCR refusals are left unchanged. Applied to flow registry errors and
    CLI login failures (RPC/dashboard inherit the humanized flow snapshot error).
- **Resource subscription utilities and binary blob cache** (`tools/src/mcp/blob_cache.rs`,
  `client.rs`, `content.rs`, `schema.rs`, `config.rs`, `registry.rs`, `cache.rs`, `lazy.rs`,
  `session.rs`):
  - Opt-in `mcp_servers.<name>.resource_subscriptions: true` generates
    `subscribe_resource` / `unsubscribe_resource` utilities only when the server explicitly
    advertises `resources.subscribe: true`; schemas/cache rows/lazy allow-list/fingerprint are
    updated, `McpClient` validates bounded URIs, tracks active subscriptions
    (`subscribed_resources()`), and the utilities accept/return bounded JSON (`ok`, `uri`,
    `subscribed`, `active`) with fail-closed missing-parameter errors.
  - Injectable `McpBlobCache` seam (`BlobKind` document/image/audio, `FileBlobCache` writing
    content-addressed sanitized filenames atomically at `0600` under
    `<profile>/cache/{documents,images,audio}`, `MemoryBlobCache` bounded test store).
    `ClientOptions.blob_cache` (wired per profile in session connections) materializes MCP
    image/audio blocks as `MEDIA:<path>`, embedded resources and `resources/read` blobs as
    saved-file markers, with decode/size/failure notices preserved; no cache keeps the prior
    explicit unavailable-in-this-build notices.
- **Supervisor snapshot push and ownership ledger** (`tools/src/mcp/snapshot_hub.rs`,
  `ownership.rs`, `supervisor.rs`):
  - `SnapshotHub` push registry with RAII subscriptions, bounded latest-event retention keyed
    by profile/server, synchronous callbacks outside the lock, JSON summary, and injectable
    `global_snapshot_hub`. `McpSupervisor::with_hub`/`with_timers_and_hub`,
    `subscribe_snapshots`, `set_owner_profile` publish `Connected`, `Updated`,
    `StateChanged`, `Shutdown` and `Removed` events from connect/reconnect/watch refresh,
    explicit refresh, maintenance/recycle/park, shutdown and removal.
  - `OwnershipLedger` tracks per-profile owner identity digests, adoption by other profiles,
    adopter release/profile/owner removal and evicts all adopters with their list when the
    owner identity changes; OAuth/stdio `identity: None` is never adoptable. The supervisor
    records owners on connect (using `adoption_identity`), exposes `ownership_ledger()` and
    `adopt_connection(profile, server, identity)`, and removes owner state on removal/shutdown.
- **Tests**: `crates/tools/tests/mcp_oauth_leases.rs` (cross-registry shared memory/file
  leases, cancel/completion release, stale/corrupt/expired reclaim, permissions),
  `crates/tools/tests/mcp_content_cache.rs` (in-memory/file cache image/audio/resource blobs
  for tool results and `resources/read`, decode/raw-base64 suppression, no-cache notices,
  session profile-cache wiring), `crates/tools/tests/mcp_resources_depth.rs` (opt-in/capability
  gating, cache rows, config parsing, fake-server subscribe/unsubscribe dispatch and URI
  validation), `crates/tools/tests/mcp_supervisor_push.rs` (mpsc push events for connect,
  list_changed refresh, explicit refresh, removal; ownership recording/adoption/eviction),
  plus unit tests in `oauth_lease.rs`, `oauth.rs` (`humanize_oauth_error`), `blob_cache.rs`,
  `snapshot_hub.rs`, and `ownership.rs`.

## Implemented (interactive connector OAuth completion, post-login discovery/reconnect and device poll seam)

- **Post-login discovery, config adoption and live reconnect** (`tools/src/mcp/oauth_session.rs`,
  `manage.rs`, `session.rs`):
  - `FlowApprovalHandler` / `FlowApprovalOutcome` injectable post-login hook on
    `OAuthFlowRegistry` (`with_approval_handler`, `start_flow_with_handler`). Default
    `DiscoveringFlowApproval` adopts `auth: oauth` on a saved HTTP entry when needed
    (`manage::adopt_oauth_auth`), validates/writes through `save_server_entry`, probes the
    configured server for tools and records a sanitized `discovery_error` on failure while keeping
    the approved token. Successful approvals drop that profile's shared connection slot
    (`invalidate_server_connection`) so the next session refresh reconnects with fresh
    credentials.
  - `poll_flow` and dashboard `snapshot_flow_by_id` now return discovered `tools` and
    `discovery_error`; `wait_flow_terminal` provides a notification-backed await for background
    login threads; cancellation/approval/error wake waiters.
- **Connection-card MCP backend and catalog install depth** (`tools/src/mcp/connector.rs`,
  `connections.rs`):
  - Injectable `McpConnectorRuntime` + `ConnectorProbe` + `ConnectorFlowStarter` seams and
    `RealMcpConnector` with an optional injectable catalog root; `manage_connections`
    `install`/`enable`/`authorize` route through it (the desktop card's `targets[].env` map is
    forwarded to install, skipped rows never call the backend, no-card initiated outcomes return
    `status: initiated`, `connect_url` and the no-card link note).
  - Catalog install keeps secrets out of config: declared env specs are validated (undeclared
    keys refused, missing required reported by name), non-secret values inline into config, card
    secret values go to profile `.env` and config keeps `${VAR}` references; prior user
    `tools.include`/`tools.exclude` filters are preserved ahead of manifest defaults; non-OAuth
    entries are probed with ephemeral env before writing anything (failed probes write nothing
    and redact exact supplied values); OAuth entries start a PKCE flow with a deferred commit
    handler that probes with approved secrets and only then writes env/config, returning the
    authorization URL first.
  - `enable` flips config, invalidates the session connection and probes tools (probe errors
    surface as `discovery_error`); `authorize` reuses cached tokens with a discovery probe
    (refusing stdio/header-auth with actionable messages) or starts a background PKCE flow via the
    shared connector registry (durable store/cross-process leases) and returns `initiated`.
- **Device poll clock/sleep seam** (`tools/src/mcp/oauth.rs`): `DevicePollSeam` /
  `SystemDevicePollSeam` and `login_device_with_seam` make RFC 8628 polling and deadline
  arithmetic deterministic for tests with virtual elapsed time and no real sleeps; existing
  `login_device` uses the system seam.
- **Tests**: `crates/tools/tests/mcp_oauth_session.rs` (injected approval tools/discovery
  error/snapshot/terminal wait; default config adoption + sanitized probe error),
  `crates/tools/tests/mcp_oauth_flow.rs` (virtual device poll seam),
  `crates/tools/tests/mcp_connector_card.rs` (card env forwarding, skipped rows, no-card
  initiated, validation errors), and unit tests in `connector.rs` (filter preservation, env
  validation/secret boundary, redaction, deferred OAuth commit, cached-token probe/stale-token
  discovery error, enable/authorize).

## Implemented (git-bootstrap catalog installs, durable flow tool rows and response cache)

- **Git-bootstrap catalog installs** (`tools/src/mcp/catalog_install.rs`, `catalog.rs`,
  `connector.rs`, `cli/src/mcp_cmd.rs`):
  - New `CatalogInstallSeam` (`resolve_git`/`run_git`/`run_bootstrap`/fs helpers) with
    `SystemCatalogInstallSeam`: clones manifest `install` repos into
    `<profile>/mcp-installs/<name>`, uses a shallow `--branch` clone for branch/tag refs and a
    full clone + `checkout` for SHA-shaped refs (or when the fast path fails), removes any prior
    checkout first (idempotent fresh checkout), and runs declared `install.bootstrap` commands
    in the checkout. Git subprocesses get the non-interactive isolated environment
    (`GIT_TERMINAL_PROMPT=0`, no hooks/fsmonitor/global config/askpass, BatchMode SSH) with stdin
    closed; diagnostics are bounded/sanitized and errors carry a `failure_class`
    (`git_missing`/`clone_failed`/`bootstrap_failed`/`config_invalid`).
  - `CatalogError` now carries `failure_class` (default `config_invalid`). `hermes mcp install`
    and `RealMcpConnector::install` (with injectable `with_install_seam`) perform the git install
    and expand `${INSTALL_DIR}` in the generated command/args; existing env-spec validation, the
    `.env`-only secret boundary, error redaction and probe-before-save behavior are preserved.
- **Durable flow tool rows** (`tools/src/mcp/oauth_flow_store.rs`, `oauth_session.rs`):
  - `OAuthFlowRecord` persists bounded normalized `tools` rows (`{name, description}`, max 64,
    name 128 chars, description 1024 chars) and `discovery_error` (max 2048 chars); validation
    rejects malformed/oversized rows on load. Approval stores these alongside status so a
    restarted registry hydrates discovered tool rows and discovery errors for terminal approvals
    (interrupted pending flows still fail closed with tools/discovery error dropped).
- **Prompt/resource response cache** (`tools/src/mcp/response_cache.rs`, `client.rs`, `inbound.rs`,
  `config.rs`, `session.rs`):
  - Injectable `McpResponseCache` seam and bounded `MemoryResponseCache`
    (`ResponseCacheConfig`: TTL, max entries, max value chars, injectable clock); successful
    `resources/read` and `prompts/get` results are cached (prompt arguments canonicalized), and
    `mcp_servers.<name>.response_cache: true` opts a session connection in.
  - Invalidation on `notifications/resources/list_changed`, `notifications/prompts/list_changed`,
    `notifications/resources/updated` (exact URI, conservative on malformed params), resource
    subscribe/unsubscribe, and transport shutdown/reconnect; oversized values are skipped.
- **Tests**: `crates/tools/tests/mcp_response_cache.rs` (in-memory server cache hits/prompt key
  canonicalization/injected-clock TTL/notification and subscription invalidation/shutdown clear
  and config parsing), `crates/tools/tests/mcp_oauth_session.rs` (restart hydration retains tools
  and discovery error; pending records drop them), `crates/cli/tests/mcp_catalog_cli.rs`
  (missing-git failure and Unix fake-git bootstrap install/idempotent reinstall), plus unit tests
  in `catalog_install.rs`, `oauth_flow_store.rs`, `response_cache.rs` and `connector.rs`.

## Implemented (CIMD hosting/publishing, pinned-port leases, durable response cache, ownership ledger and delivery seam)

- **CIMD document model, publication and hosting** (`tools/src/mcp/cimd.rs`,
  `gateway/src/api_server/dashboard/mcp_oauth.rs`, `mod.rs`):
  - Typed `CimdDocument` matching the upstream published `client-metadata.json` (public native
    client, auth-code + refresh grants, exact loopback `host × CIMD_PORTS` callback list),
    strict validation (HTTPS CIMD `client_id`, no secrets/unknown fields, loopback `/callback`
    redirects, bounded sizes) and `validate_for_config` (configured `client_metadata_url` and
    pinned host/port must be declared). `CimdDocumentPublisher` with atomic
    `FileCimdPublisher` and `MemoryCimdPublisher`, plus pure `serve_cimd_document` and a public
    token-free dashboard route `GET /oauth/client-metadata.json` for self-hosted deployments.
  - Catalog manifests accept validated `auth.oauth.flow: browser|device`.
- **Cross-process pinned-port leases and OAuth edges** (`tools/src/mcp/port_lease.rs`,
  `oauth.rs`, `oauth_lease.rs`):
  - Injectable `PinnedPortLeaseStore` (`MemoryPinnedPortLeaseStore`,
    `FilePinnedPortLeaseStore` under `<profile>/mcp-oauth-ports/<port>.lease`, 0600,
    `create_new`, stale/corrupt reclaim, `sweep`) and `PinnedPortGuard` RAII release.
  - `login_authorization_code` acquires a lease before binding a CIMD pinned port
    (`acquire_first_free_port`, releasing on bind failure) and claims a cached/explicit pinned
    port in the CIMD range before binding; lease lives until the callback exchange completes.
  - Flow-lease stores gained `sweep(profile, now)` (file leases expire/corrupt cleanup, invoked
    on flow start); `humanize_oauth_error` now also covers `invalid_token`,
    `login_required`/`consent_required`/`interaction_required`,
    `temporarily_unavailable`/`server_error`, and `invalid_request`.
- **Durable prompt/resource response cache extension** (`tools/src/mcp/response_cache.rs`,
  `session.rs`):
  - `FileResponseCache` implements the existing `McpResponseCache` seam on top of
    `<profile>/cache/mcp_response_cache.json` (0600 atomic writes, `create_new` cross-process
    write lock with stale/corrupt reclaim) with the same TTL config, injectable clock, bounded
    entries/value size, canonical prompt keys and invalidate-all/kind/resource contract as
    `MemoryResponseCache`; opts a session connection into a durable profile cache when
    `mcp_servers.<name>.response_cache: true`.
- **Durable ownership and supervisor snapshot delivery seam**
  (`tools/src/mcp/ownership.rs`, `snapshot_delivery.rs`, `supervisor.rs`):
  - `OwnershipStore` (`MemoryOwnershipStore`, `FileOwnershipStore` per profile
    `<profile>/cache/mcp_ownership.json`, 0600 atomic) backing `OwnershipLedger::with_store`;
    profiles hydrate lazily and every register/adopt/release/remove mutation persists (generation
    and adopters survive restarts; corrupt files fail soft as empty). Supervisor constructors
    `with_timers_hub_and_ownership` / `with_durable_ownership` inject the durable ledger.
  - `SnapshotHttpTransport` + `WebhookSnapshotSink` with validated endpoint config (HTTPS or
    loopback HTTP, no URL credentials/query/fragment, bounded attempts/backoff), injectable
    `SnapshotRetrySleeper`, retryable 408/425/429/5xx handling, bounded history, redacted
    authorization header/Debug, and `subscribe_snapshot_delivery` forwarding hub events.
- **Post-login rollback and device-flow card selection** (`tools/src/mcp/oauth_session.rs`,
  `manage.rs`, `connector.rs`):
  - `FlowApprovalOutcome.rollback` plus `RollbackDiscoveringFlowApproval` and detailed probe
    failures (`ProbeFailure { message, initialized }`, `probe_server_detailed`/
    `probe_configured_server_detailed`): a server that never initialized restores the pre-flow
    token/client snapshot and fails the flow closed; initialized-but-discovery-failed keeps the
    grant with `discovery_error`. Card install commit failures request rollback; default
    `DiscoveringFlowApproval` preserves its prior keep-token behavior.
  - `ConnectorDeviceFlowStarter`/`BackgroundDeviceFlows` select RFC 8628 device authorization
    for `oauth.flow: device` in card `authorize` and OAuth `install` (first prompt returns
    verification URL + user code; background polling runs the approval hook and invalidates the
    live connection).
- **Tests**: `crates/tools/tests/mcp_oauth_session.rs` (rollback token restore/fail-closed),
  `crates/tools/tests/mcp_oauth_leases.rs` (lease GC sweep),
  `crates/gateway/src/api_server/dashboard/mcp_tests.rs` (public CIMD route), and unit tests in
  `cimd.rs`, `port_lease.rs`, `response_cache.rs` (durable file cache persistence/locking),
  `ownership.rs`, `snapshot_delivery.rs`, `connector.rs` (device-flow authorize/install,
  rollback flag) and `oauth.rs` (humanizer extensions).

## Implemented (CIMD self-hosted publishing, login-mode probes, supervisor cache knobs and HTTP/stream delivery)

- **Self-hosted CIMD publishing** (`tools/src/mcp/cimd.rs`, `oauth.rs`, `cli/src/mcp_cmd.rs`,
  `cli/src/main.rs`, `gateway/src/api_server/dashboard/mcp_oauth.rs`):
  - `load_checkout_default_document` / `resolve_default_document` read and validate a checkout's
    `website/static/oauth/client-metadata.json` (size/JSON/field validation, fail-closed fallback
    to the built-in default); `CimdDocument::for_self_hosted` builds the pinned-port document
    and verifies it against the server's `oauth` config.
  - Profile publishing helpers (`profile_cimd_path`, `load_profile_document`,
    `publish_profile_document`, `publish_profile_document_for_config`) write
    `<profile>/oauth/client-metadata.json` atomically, skip identical rewrites, and treat
    missing/corrupt/invalid saved documents as absent. Browser CIMD logins automatically publish
    the matching document when CIMD is actually presented, and the public dashboard
    `GET /oauth/client-metadata.json` serves a valid saved profile document before falling back
    to the built-in default.
  - CLI `hermes mcp cimd [--publish] [--client-id <url>] [--output <path>] [--checkout <dir>]
    [--json]` reports the effective hosted document/source/saved state and publishes the
    profile/config-derived, explicit-client-id or checkout-default document.
- **Probe login-mode flag** (`tools/src/mcp/manage.rs`, `connector.rs`, `oauth_session.rs`,
  `cli/src/mcp_cmd.rs`):
  - New `ProbeOptions { login_mode }` and `probe_server_with_options` /
    `probe_server_detailed_with_options` / `probe_configured_server_with_options`. In login mode
    an OAuth server must have a cached token before connecting (failing closed with `initialized:
    false`), so an anonymous `initialize`/`tools/list` server never passes as a successful login;
    normal probes are unchanged.
  - `ConnectorProbe::probe_with_mode` forwards the flag (custom probes default to `probe`;
    `SystemConnectorProbe` calls the shared probe with `ProbeOptions::login()`). Card-install
    post-login probes, flow-registry post-login discovery and the CLI `hermes mcp login`
    verification probe use login mode.
- **Supervisor response-cache YAML knobs and default caching**
  (`tools/src/mcp/config.rs`, `response_cache.rs`, `session.rs`, `supervisor.rs`):
  - `mcp_servers.<name>.response_cache` now accepts a bool or a mapping (`enabled`,
    `ttl_secs`/`ttl_seconds`, `max_entries`, `max_value_chars`), clamped to safe bounds with
    tolerant malformed-field fallback. Top-level `mcp.response_cache` supplies profile defaults
    through `response_cache_config_from_yaml` / `response_cache_config_for_profile` /
    `response_cache_config_for_server`; session connections use the per-server mapping or
    profile defaults.
  - `McpSupervisor::set_response_cache_config` / `response_cache_config` expose the effective
    bounds (explicit override, else owner-profile YAML, else defaults). The standalone supervisor
    now honors a server's `response_cache` opt-in by default (an explicitly injected
    `ClientOptions.response_cache` still wins), building a durable `FileResponseCache` for a
    profile/owner home or a bounded `MemoryResponseCache` when no home is known, for both
    `connect` and `connect_all`.
- **Built-in HTTP delivery transport and stream framing**
  (`tools/src/mcp/snapshot_delivery.rs`):
  - `ReqwestSnapshotTransport` implements `SnapshotHttpTransport` with a blocking reqwest client,
    bounded timeout (default 15s, clamped), no redirect following, bounded response body/error
    text, header name/value validation, redacted Debug and injectable `with_client`.
  - `SnapshotStreamMode::{Sse, WebSocket}`, `encode_snapshot_frame` (SSE `event: mcp.snapshot` +
    JSON `data`, or bare WebSocket JSON text frame) and `subscribe_snapshot_frames` (bounded
    broadcast receiver plus RAII hub subscription) provide the framing seam for live SSE/WebSocket
    server bindings.
- **Tests**: `crates/tools/tests/mcp_probe_login_mode.rs` (anonymous normal probe vs login-mode
  token gate and token-presence round trip), `crates/cli/tests/mcp_cimd_cli.rs` (profile publish,
  config client-id selection, explicit output/client-id, checkout document loading, invalid URL),
  `crates/gateway/src/api_server/dashboard/mcp_tests.rs` (saved profile document hosting and
  corrupt fallback), unit tests in `cimd.rs` (checkout loading/fallback, profile publication
  idempotence/corruption, eligibility-pinned configs), `response_cache.rs` (mapping bounds,
  profile YAML defaults, per-server parsing), `supervisor.rs` (YAML/override config, memory and
  durable profile cache hits through an in-memory transport) and `snapshot_delivery.rs` (SSE/WS
  frames, loopback reqwest POST headers/body truncation, invalid URL/header failures).

## Implemented (dashboard snapshot push bindings and live CIMD document rebinding)

- **Dashboard MCP snapshot push routes** (`gateway/src/api_server/dashboard/mcp_snapshots.rs`,
  `mod.rs`, `ws.rs`, `tools/src/mcp/snapshot_hub.rs`, `snapshot_delivery.rs`):
  - `GET /api/mcp/snapshots` returns the retained latest supervisor events for the resolved
    profile (`?profile=` sibling scoping like other dashboard routes) as `{profile, snapshots}`.
  - `GET /api/mcp/snapshots/stream` is an authenticated SSE stream of `event: mcp.snapshot`
    frames from `subscribe_snapshot_frames` (raw wire frames, `Cache-Control: no-cache`,
    `x-accel-buffering: no`, bounded 64-event broadcast buffer, 15s keepalive comments).
  - `GET /api/mcp/snapshots/ws` is a WebSocket text-frame stream authenticated through the
    existing ticket/token/cookie `ws_authenticate` gate (new `mcp-snapshots`/`snapshots` ticket
    socket name; `mcp-snapshots` path exempted from the generic gate like other sockets), shares
    the bounded WebSocket permit pool, closes with 4401 on session sign-out, and emits bounded
    `lagged` notices on slow readers.
  - New `subscribe_snapshot_frames_filtered` filters events before channel insertion; the
    dashboard streams filter to the resolved profile (events published without a profile stay
    visible to every stream). `SnapshotHub::latest_events` exposes deterministic retained events
    for the JSON route; tests inject an isolated hub through
    `DashboardState::set_mcp_snapshot_hub` (default `global_snapshot_hub()`).
- **Live profile CIMD document rebinding** (`tools/src/mcp/cimd_watch.rs`, `cimd.rs`,
  `manage.rs`, `gateway/src/api_server/dashboard/{config_admin,mcp_oauth}.rs`,
  `gateway/src/api_server/mod.rs`):
  - `profile_document_for_config` factors the document builder out of
    `publish_profile_document_for_config`; `reconcile_profile_cimd_document` reads the profile's
    `config.yaml` and rebinds `<profile>/oauth/client-metadata.json` when the selected OAuth MCP
    entry changes (first server in name order declaring `oauth.client_metadata_url`, else first
    `auth: oauth` server). Custom URLs publish immediately; ordinary OAuth servers only update an
    existing document; configs with no OAuth entry preserve manually published documents; an
    OAuth entry that disables/pins CIMD clears the saved document. Malformed YAML or config read
    failures return an error and keep the last saved document.
  - `CimdConfigWatch` hashes `config.yaml` content and reconciles only on change, retrying a
    failed version with a single first-failure notice (`CimdWatchPoll::{Unchanged, Rebound,
    Failed { error, first_time }}`). `manage` config writers (`write_entry`/`remove_server`/
    `set_enabled`/`replace_servers`, covering CLI/RPC/dashboard/card ownership) rebind best-effort
    after writes; dashboard `PUT /api/config` and `PUT /api/config/raw` rebind synchronously;
    the public `GET /oauth/client-metadata.json` route reconciles before serving; and the gateway
    API server runs a cancellation-aware 5s config watcher with an initial startup reconcile.
- **Tests**: `crates/gateway/src/api_server/dashboard/mcp_tests.rs` (snapshot list auth/profile
  filtering, SSE frame delivery/auth/header, WebSocket token + named-ticket delivery and
  unauthenticated rejection, dashboard config edit rebind/direct-edit lazy reconcile/disable
  clear), and unit tests in `cimd_watch.rs` (custom URL publish/rebind/default fallback/removal,
  manual-document preservation, watcher failure retry/first-time notice, manage-write hook) and
  `snapshot_delivery.rs` (filtered frame forwarding).

## Remaining gaps

- **Session wiring**: RPC/gateway turns and interactive CLI refresh between turns (and the CLI
  re-polls slow-starting servers before each turn); an in-flight turn still keeps the tool array
  it started with, and one-off `hermes cron tick`/`cron run` now merge MCP tools but remain
  otherwise prompt-only (native toolsets/scripts/skills stay in the daemon path).
  Cross-profile adoption covers live HTTP connections in the session connection cache; the
  standalone `McpSupervisor` records ownership/adoption in an injectable durable ledger and can
  scope events to an owner profile, but remains a single-process supervisor without an
  owner-reload orphan re-registration callback at the registry layer (the session layer
  re-evaluates adoption on the adopter's next turn).

- **OAuth (remaining gaps)**: durable flow records retain terminal outcomes plus discovered
  `tools`/`discovery_error` across profile restarts, and active cross-process leases fence live
  flows (a gateway restart still interrupts pending flows closed rather than resuming them).
  Dashboard non-OAuth MCP lifecycle/
  management routes are already ported in `mcp_admin.rs`; explicit login surfaces (`hermes mcp
  login`, dashboard/RPC flow start, `add --auth oauth`, `manage_connections authorize/install`)
  start authorization directly so they do not depend on a server's anonymous 401 challenge.
  Card `authorize`/OAuth `install` now honor `oauth.flow: device` (with an injectable starter
  seam). Probe login-mode is now a separate flag (`ProbeOptions { login_mode }`, `ConnectorProbe::
  probe_with_mode`) used by post-login verification probes. CIMD document generation/validation,
  checkout static-document loading, automatic profile publishing on CIMD login, the
  `hermes mcp cimd` CLI and the public dashboard hosting route are ported; pinned CIMD/cached
  ports take a cross-process lease before binding. Saved profile CIMD documents are
  live-rebound/cleared on config edits through manage config writes, dashboard config routes,
  the public document route and a gateway config watcher (selection by first configured OAuth
  server, manual documents preserved when no OAuth server is configured).
  Provider-specific token/registration humanizers cover the common
  invalid_grant/invalid_client/invalid_scope/invalid_token/login-required/device/registration-
  metadata classes above, and device flow remains deliberately atomic (failed grants preserve
  prior state; no partial DCR checkpoint). Card OAuth installs probe before committing
  config/env and request token rollback on commit failure; the default discovering approval keeps
  a stale-token `discovery_error` unless the rollback approval variant is injected.
- **Interactive capabilities**: TUI renders bounded host-registry pending cards for polling,
  safe consent/decline/cancel and sampling preview/cancel, but typed free-form elicitation and
  URL-mode consent still route through the full `clarify`/`approval` surfaces; the Ink/Desktop
  specific host cards and upstream's deprecated sampling MRTR behavior are not ported. Streamable HTTP session-expired
  recovery remains at the supervisor/explicit `reconnect()` layer (SSE stream resume and protocol
  re-negotiation on reconnect are supported).
- **Resources/prompts/events (remaining gaps)**: MCP event webhook delivery/signing and
  verification/terminated/gap/ignored control handling plus refresh-loop wake and route-removal
  release are ported, and resource subscription utilities plus binary blob/document-cache
  materialization are now implemented. Prompt/resource text response caching is opt-in bounded
  TTL with notification invalidation and a durable profile `FileResponseCache`; per-server
  `response_cache` mappings and top-level `mcp.response_cache` TTL/max-entry/value-size YAML
  knobs now apply to sessions and the standalone supervisor (which honors the opt-in cache by
  default with an injectable/profile `FileResponseCache` or memory fallback). The experimental
  delivery modes `poll`/`push` (unimplemented upstream as well) are not ported, and a subjective
  event-approval UI bridge remains injectable with a fail-closed default.
- **Supervisor (remaining gaps)**: the standalone supervisor has a durable per-profile
  ownership/adoption ledger (`OwnershipStore`/`FileOwnershipStore`) and an injectable snapshot
  push hub with an HTTP/webhook delivery sink seam (retry/backoff/redaction/history) plus
  `subscribe_snapshot_delivery`; a built-in `ReqwestSnapshotTransport` and SSE/WebSocket frame
  broadcast seam (`encode_snapshot_frame`, `subscribe_snapshot_frames`) are provided, and the
  dashboard mounts `/api/mcp/snapshots` (JSON), `/api/mcp/snapshots/stream` (SSE) and
  `/api/mcp/snapshots/ws` (WebSocket) over an injectable hub with profile filtering. Per-call
  in-flight cancellation remains session-bound. Lifecycle decisions are available synchronously
  via `run_maintenance(now)` and an optional background task driven by injectable timers.
- **CLI/dashboard**: curses/arrow-key interaction remains unported (the numbered catalog picker,
  catalog install tool checklist and git-bootstrap catalog installs are now ported in
  `mcp_picker.rs` / `mcp_cmd.rs` / `catalog_install.rs`). Dashboard non-OAuth MCP server/catalog REST routes are
  ported in `mcp_admin.rs`; RPC `mcp.servers.add/set_api_key/test/remove/status` lifecycle
  methods and catalog `suggest` metadata are wired (CLI add/remove/test/configure/install
  remain available).
