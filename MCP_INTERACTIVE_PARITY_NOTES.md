# MCP interactive OAuth and remaining capabilities — parity notes and gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/mcp/oauth.py`, `tools/mcp/oauth_device.py`, `tools/mcp/oauth_manager.py`,
`tools/mcp/oauth_provider.py`, `tools/mcp/sampling.py`, `tools/mcp/elicitation_form.py`,
`tools/mcp/schema.py`, `tools/mcp/schema_cache.py`, `tools/mcp/health.py`,
`tools/mcp/handlers.py`, `tools/mcp/registration.py`, `hermes_cli/mcp_config.py`,
`hermes_cli/mcp_security.py`, `tui_gateway/mcp_oauth_sessions.py` and
`tests/tools/mcp/*`.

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

## Remaining gaps

- **Session wiring**: a running session does not pick up `tools/list_changed`; interactive chat
  builds its tools once, so a server still connecting at startup is missing until restart. The
  one-off `hermes cron tick` / `cron run` commands offer no tools at all, MCP included.

- **OAuth**: CIMD client metadata documents, provider-specific defaults (Figma allowlist /
  Google offline access / monday / Entra issuer templates), proxy/dashboard/TUI-gateway
  callback relay sessions (`tui_gateway/mcp_oauth_sessions.py`), paste-the-redirect-URL
  fallback, cross-process advisory refresh lock fence (flock), issuer-binding of stored
  refresh tokens (`.meta.json` issuer comparison/stripping), and background "authorize even
  if anonymous" login probe semantics are not ported. Device flow does not persist partial
  DCR state on failure (deliberately atomic).
- **Interactive capabilities**: remote (HTTP/SSE) server-initiated sampling/elicitation
  requests are not answered (stdio transport is supported); sampling tool-use loops,
  rate limiting / per-server audit metrics, model hint routing and allowed-model policies are
  integration responsibilities of the injected handler; form-field-by-field interactive
  prompting/curses form UI and approval-surface bridge are not ported.
- **Resources/prompts**: events (`list_event_types` / `subscribe_event` / `unsubscribe_event`)
  utilities, resource subscriptions/updated notifications, and schema-cache lazy startup
  (`lazy: true` registration without spawning) are not ported. Prompt/resource content caching
  and document-cache materialization for binary blobs remain placeholders.
- **Supervisor**: no long-lived keepalive/idle/max-lifetime parking task, circuit breaker,
  cross-profile connection adoption/shared-connection identities, park/revival probing,
  per-call in-flight cancellation or restart-storm cooldown; supervisor snapshots are
  explicitly refreshed by notifications/callers rather than pushed into a global registry.
- **CLI/dashboard**: catalog/picker/presets, curses tool checklist editing, and
  `hermes mcp add --auth oauth` performing the interactive dance during `add` (it directs to
  `hermes mcp login <name>`) are not ported.
