# Web dashboard parity notes and explicit gaps

Upstream sources: `hermes_cli/web_routers/` (`status.py`, `sessions.py`,
`chat_ws.py`, `models.py`, `config_env.py`, `tools.py`, `skills.py`,
`dashboard_ui.py`), `hermes_cli/dashboard_auth/` (`cookies.py`,
`token_auth.py`, `middleware.py`, `routes.py`, `public_paths.py`,
`ws_tickets.py`), `web/src/*`, and the session routes in
`gateway/platforms/api_server.py` at pinned
`403e21026342e4fb5856fee10926213e10b9e678`.

This port adds a bounded dashboard surface to the existing API server listener
(`crates/gateway/src/api_server/dashboard/`) without changing `/health`,
`/v1/*`, the `/p/<profile>/` prefix behavior, or gateway CLI commands. The UI
is an embedded, self-contained HTML/CSS/JS client compiled into the binary
with `include_str!`; CI needs no Node toolchain.

## What works

- **Auth gate** (`dashboard::gate`): fail-closed on every non-public dashboard
  route. Public paths match upstream `PUBLIC_API_PATHS` (`/api/health`,
  `/api/status`, `/api/config/defaults`, `/api/config/schema`,
  `/api/model/info`, `/api/dashboard/themes`, `/api/dashboard/plugins`,
  `/api/cron/fire`) plus `/`, `/login`, `/assets/*`, `/favicon.*`, auth
  bootstrap routes, and `/api/auth/providers`.
- **Credentials**: deployment token from `HERMES_DASHBOARD_SESSION_TOKEN`
  (literal or `file:<path>`, otherwise freshly minted per process), accepted as
  `Authorization: Bearer`, `X-Hermes-Session-Token`, or a login-minted session
  cookie. Comparisons are constant-time; bearer wins over other credentials.
  Login mints a random 256-bit, 12 h, in-memory session; logout revokes it.
  Password login is throttled to 10 attempts / 60 s per peer address (in-memory
  sliding window, 4096-bucket cap, 429 `Too many login attempts`). Auth events
  append JSON lines to `<profile>/logs/dashboard-auth.log` with token-like fields
  dropped, values bounded to 256 chars, and 5 MiB x 3 rotation.
- **OIDC refresh**: an expired opaque OIDC cookie session is transparently
  refreshed once through the configured provider's `grant_type=refresh_token`
  endpoint (rotated refresh token persisted, `expires_at`/`expires_in` renewed,
  cookie re-issued) while the record is within a 30 day refresh grace window.
  Refresh success/failure is audited; a rotated refresh token is revoked on
  logout. Refresh failures reject the session (expired) or return 503
  (provider unreachable) without dropping the cookies.
- **Cookies / CSRF**: `hermes_session_at` is `HttpOnly`, `SameSite=Lax`,
  `Path=/`, and `Secure` + `__Host-` under HTTPS (`X-Forwarded-Proto: https`).
  Cookie-authenticated unsafe requests require `Origin` to match the listener
  origin (or be absent with no `Sec-Fetch-Site`, the native/curl shape) and
  reject `Sec-Fetch-Site: same-site|cross-site`; bearer/session-header requests
  carry their own credential and skip cookie write checks. Logout clears bare,
  `__Host-` and `__Secure-` variants.
- **Host guard / headers**: dashboard routes validate the `Host` header against
  the bound host (loopback aliases accepted only for loopback binds; `0.0.0.0`
  is wildcard). Responses add `nosniff`, `no-referrer`, `no-store` for API/HTML,
  and the UI carries a self-only CSP.
- **Auth routes**: `GET /login`, `POST /auth/password-login` (token provider
  `session-token`), `POST /auth/login`, `POST /auth/logout`,
  `GET /api/auth/providers`, `GET /api/auth/me`, `POST /api/auth/ws-ticket`
  (30 s single-use in-memory ticket with TTL cap, bound to the caller identity).
- **OAuth/OIDC login**: when `HERMES_DASHBOARD_OIDC_ISSUER` and
  `HERMES_DASHBOARD_OIDC_CLIENT_ID` are configured (optional
  `HERMES_DASHBOARD_OIDC_CLIENT_SECRET` / `HERMES_DASHBOARD_OIDC_SCOPES`),
  `GET /auth/login?provider=self-hosted` discovers
  `{issuer}/.well-known/openid-configuration` (https or loopback http, origin +
  advertised issuer pinned), generates S256 PKCE + state + nonce in an
  HttpOnly 10 min `hermes_session_pkce` cookie (`SameSite=None; Secure` under
  HTTPS), and redirects to the advertised authorization endpoint.
  `GET /auth/callback` validates the cookie/state/expiry, exchanges the code at
  the token endpoint with `code_verifier` (optional confidential-client Basic
  or `client_secret_post`), validates ID-token `iss`/`aud`/`exp`/`nbf`/`iat`/
  `nonce` and RS256/384/512 signatures against the discovered JWKS when
  advertised, fetches `userinfo_endpoint` with the access token to map
  `sub`/`email`/`name`/`org_id`/`groups` (ID-token claims as fallback; sub must
  agree), then mints the existing opaque `hermes_session_at` cookie and
  `/api/auth/me` reports the mapped identity. `/auth/login` also accepts the
  `oidc` alias; `/api/auth/providers` and `/api/status` advertise the provider
  when configured. `/auth/logout` revokes the refresh token at the discovered
  `revocation_endpoint` best-effort, clears session + PKCE cookies, and revokes
  the in-memory session.`
- **Status / metadata**: `GET /api/status` (version, gateway state, auth shape,
  active-session count, components; host paths/PID only on loopback, matching
  upstream's gated withholding), `GET /api/health`, `GET /api/config/defaults`,
  `GET /api/config/schema`, `GET /api/model/info`, `GET /api/dashboard/themes`,
  `GET /api/dashboard/plugins`.
- **Sessions**: `GET /api/sessions` (limit/offset/order/archived/source/
  min_messages/full filters, `sessions` + `data` + `total` + `storage`),
  `GET /api/sessions/stats`, `GET /api/sessions/{id}` (exact id, title or unique
  prefix resolution; both top-level row and `session` object),
  `GET /api/sessions/{id}/messages` (limit/offset/order validation, normalized
  stored `Message` rows to OpenAI-style wire rows, pagination envelope), and
  `POST /api/sessions/{id}/chat` synchronous completion.
- **Session mutations**: dashboard-authenticated `POST /api/sessions` (create),
  `PATCH /api/sessions/{id}` (rename/title, pin, archive, hidden, unread,
  end_reason), `DELETE /api/sessions/{id}`, `POST /api/sessions/{id}/fork`,
  `POST /api/sessions/{id}/model` (session model lock), `GET
  /api/sessions/{id}/export` (session metadata + full message transcript),
  and `GET /api/sessions/{id}/status` (derived lifecycle/status projection).
  Dashboard requests reuse the same bounded SQLite session-resource rules as
  the API-key gateway routes (title conflict validation, deleted-id tombstone
  fence, orphaned children, on-disk session snapshot cleanup) and resolve
  exact id / title / unique prefix targets. Gateway API-key callers keep the
  existing `/api/sessions` behavior.
- **Chat streaming**: `POST /api/sessions/{id}/chat/stream` emits named SSE
  events (`run.started`, `message.started`, `assistant.delta`,
  `tool.started`, `tool.completed`, `approval.request`, `assistant.completed`,
  `run.completed`/`error`, `done`) through the existing runtime turn loop and
  session store, with 10 s keepalives, cancellation on disconnect, and the
  existing concurrency-slot limit. Turns stamp `source=api_server`.
- **WebSocket chat (`/api/ws`)**: upgrades authenticate with a single-use
  `?ticket=` from `POST /api/auth/ws-ticket` (or `?token=` deployment token /
  bearer / session cookie fallback). The socket is bridged to the existing
  `hermes-rpc` JSON-RPC dispatcher (`gateway.ready`, `session.create`,
  `session.resume`, `prompt.submit` streaming `message.start`/`message.delta`/
  `message.complete`, `session.events.since` replay, stop/steer, approvals),
  with 16 MiB frame cap, bounded per-connection mailbox, bounded replay ring,
  and a 64-session live-session cap that evicts idle unsubscribed sessions or
  refuses with `SESSION_BUSY`. 32 concurrent dashboard WS connections max.
- **WebSocket event channels (`/api/pub`, `/api/events`)**: same ticket /
  token / cookie / bearer auth gate and host guard. `?channel=` must match
  `A-Za-z0-9._-` (1-128 chars). `/api/pub` accepts bounded text/binary frames
  (1 MiB) and fans them out over `/api/events` subscribers on the same channel
  (bounded 64-frame broadcast buffer, 256 channels, 64 subscribers/channel,
  32 concurrent sidecar sockets; slow subscribers receive a `lagged` JSON
  frame). Channels are cleaned up when their last subscriber leaves.
- **WebSocket PTY (`/api/pty`)**: same ticket/cookie/bearer auth gate; bridges
  the local `hermes-exec` PTY backend to binary output frames and text/binary
  input, consumes `\x1b[RESIZE:cols;rows]` and JSON `resize`/`cancel`/`input`
  controls, supports optional `?command=` (default interactive shell) and
  validated `?cwd=`, caps frames (128 KiB), input (64 KiB), output (4 MiB) and
  concurrent terminals (4), and kills the process group on disconnect/cancel.
- **WebSocket console (`/api/console`)**: same auth gate; JSON ready/ping/pong/
  input/command/output/complete/error/cancel frames over the local terminal
  backend, 60 s command timeout, 4 KiB command cap, 50k output-char cap and
  per-connection cancellation that kills the process. 4 concurrent consoles.
- **Models / providers**: `GET /api/model/options` (also `/api/providers` and
  `/api/models`): canonical provider catalog with curated models, credential
  presence resolved through the profile's layered `.env` (`ProfileEnv`) plus
  the process environment, current flags, configured custom providers and a
  saved-current-route fallback; `GET /api/model/recommended-default`.
  `POST /api/model/set` supports the `main` scope only: it atomically updates
  `model.default`, `model.provider` and `model.base_url` in `config.yaml`
  (comment-preserving dotted edits; rejects `api_key` writes and auxiliary
  slots).
- **Config / env redaction**: `GET /api/config` strips top-level `_` keys,
  flattens the model section like upstream `_normalize_config_for_web`, masks
  credential-shaped keys to `***` while preserving `${VAR}` placeholders, and
  passes string values through `hermes_tools::redact::redact_sensitive_text`.
  `GET /api/env` returns the `OPTIONAL_ENV_VARS` catalog plus custom profile
  `.env` rows with `is_set` booleans and `«redacted-secret»` previews only.
- **Tools / skills**: `GET /api/tools/toolsets` (ported registry toolsets,
  tool names, api_server platform enablement), `GET /api/tools/terminal/backends`
  (local active, other backends `needs_setup`), `GET /api/skills` (all local
  profile skills including disabled with `enabled`/`locked`/`usage`/
  `provenance` fields), `GET /api/skills/content?name=...` (bounded SKILL.md
  via the existing safe `SkillsTool::view`).
- **Embedded UI**: `GET /`, `/login`, `/assets/dashboard.css`,
  `/assets/dashboard.js`, `/assets/login.js`, `/favicon.svg` / `/favicon.ico`
  implement token login, logout, status cards, session browser with transcript,
  live SSE chat, models, redacted config and tools/skills views without any
  external asset or network fetch. Session detail exposes create, rename, pin,
  archive, fork, export, delete and status actions; the Models tab reads live
  options and saves the main model route. The login pages reveal a self-hosted
  OIDC button when `/api/auth/providers` advertises it, and the chat tab has a
  `Connect WS` affordance that mints a ticket and opens `/api/ws` (chat
  submission still uses the SSE path).

## Explicit gaps / bounded behavior

- **OIDC limits**: one self-hosted provider configured via env only (no
  `dashboard.oauth.self_hosted` config-file merge, plugin provider registry,
  multi-provider login chooser, portal/Nous device-code flow, refresh-token
  rotation, native RFC 8252 loopback PKCE exchange, native HTTP profile
  binding, Webapp sign-in binding, or opaque bearer verification of OIDC
  access tokens on REST). ID-token signature verification supports RS256/384/
  512 via JWKS; ES*/PS* algorithms are rejected. If discovery omits `jwks_uri`
  the port requires `userinfo_endpoint` and validates claims there instead of
  a signature (a deliberate bounded fallback for loopback IdPs). No completed-
  callback replay cache, auth body-limit middleware, public-host redirect,
  native RFC 8252 browser flow, refresh single-flight/replay cache, or
  private-launch refusal. Session expiry uses the token `expires_in` capped at
  12 h; expired cookie sessions refresh once per request through the OIDC
  provider (no proactive background refresh and WebSocket cookie upgrades still
  reject an expired record).
- **WebSocket chat limits**: `/api/ws` always uses the in-process `hermes-rpc`
  profile backend (`source=tui`, `tui_gateway` method surface) rather than the
  dashboard's SSE runtime path, and has no profile binding, host-terminal/audio
  socket ticket scoping, close-time socket revocation on logout for already-open
  sockets, subprotocol ticket transport (`hermes-gateway-ticket.*`) or
  `?internal=` server credential. Failure before upgrade returns HTTP 401
  rather than Starlette's pre-accept close codes. `/api/pub`/`/api/events` are
  channel fan-out sidecars only; the PTY child does not yet publish its
  `tui_gateway` emits into `/api/pub`, and subscriptions are process-local (no
  cross-gateway relay).
- **PTY/console limits**: `/api/pty` launches the local shell/`?command=`
  rather than the Node `hermes --tui` child; no keep-alive PTY registry,
  reattach, active-session marker file, workspace picker, terminal-size query
  responder configuration, xterm replay ring, or stalled-input takeover.
  `/api/console` does not port `HermesConsoleEngine`'s curated commands,
  confirmations, `clear`/`exit` statuses or in-process profile/tool scope; it
  runs each line as a local shell command through the terminal backend and
  emits upstream-shaped ready/output/complete/error frames.
- **One profile per listener**: no `?profile=` switching; the dashboard reads and
  writes the profile served by this gateway only.
- **Session mutations**: create/rename/pin/archive/delete/export/fork/model-lock
  and status are ported, but there are still no import/prune/bulk-delete/
  mutation-snapshot/revision-receipt/search/timeline/around routes and no
  simulated-vs-destructive profile rule (`?profile=` is ignored). Chat routes
  still accept a new session id and auto-create it (upstream requires an
  existing row first). Compression-chain projection, hidden/child lineage
  rules, newest-descendant resolution, active-session lease guards and lifecycle
  maintenance are not ported; export emits the session row plus active and
  compacted messages in storage order rather than upstream's streaming
  keyset-paged JSON encoder.
- **Message projection**: stored Rust `Message` payloads are normalized to
  OpenAI-style wire rows; upstream display-only projections (compaction summary
  replacement, scaffold hiding, steer/withheld prompt text, tool labels,
  `display_content`, inline image stripping) and invalid-image validation are
  not ported. Message IDs are the local SQLite sequence, timestamps come from the
  stored column, and compaction lineage is not merged into one transcript.
- **Session listing approximations**: `sources`/`exclude_sources`/`cwd_prefix`/
  title/search filters, pinned backfill, compression-tip projection, subagent
  rules, and corrupt-store `storage` state are not implemented. Sorting by
  `created` uses `started_at` with last-active fallback; listing reads up to
  100k rows to compute an exact total.
- **Chat runtime limits**: no model lock, route/provider overrides, reasoning or
  service-tier options, idempotency keys, live-owner bot-chat handoff, turn
  transcript messages in `run.completed`, or approval answer plumbing from the
  SSE client (approval events are forwarded but the UI has no approval card).
  `/api/sessions/{id}/chat/stream` auto-creates missing sessions and emits no
  durable `/v1/runs` status entry.
- **Models**: offline canonical catalog + profile custom providers only; no live
  provider probes, credential pools/quotas/usage windows, pricing/capability
  metadata, models.dev merge, auxiliary/MoA slot editing, auxiliary scope on
  `/api/model/set`, or model assignment side effects on live sessions (the
  saved default applies to new sessions; per-session locks use
  `/api/sessions/{id}/model`).
- **Config / env writes**: config/env remain read-only except the bounded
  main-model assignment route above. No `PUT /api/config`, raw YAML editing,
  env set/delete/reveal, custom endpoint CRUD/validate, provider OAuth, or
  dashboard font/theme/plugin persistence. `/api/env` catalog provider metadata
  is simplified (provider grouping/category metadata are not derived from the
  unified catalog).
- **Tools / skills**: read-only. No toolset toggle/env/provider/model/post-setup
  writes, terminal backend selection, computer-use status, skill editor/create/
  toggle/lock/hub/usage/lock provenance. `provenance` is always `agent`,
  `locked` false and `usage` 0; plugin/bundled/hub/external classification is
  not implemented. Terminal backend probes report non-local backends as
  `needs_setup` without probing Docker/SSH/Modal/Daytona.
- **Dashboard plugins / themes**: plugin discovery/hub/install/assets and theme
  definitions/user theme discovery are not ported; only the built-in theme name
  list and active `dashboard.theme` value are returned. No `/ds-assets/`,
  `/fonts/`, `/dashboard-plugins/` routes.
- **Other web routers**: analytics, cron UI, MCP OAuth, files/uploads, audio,
  ops/diagnostics, profiles, git, messaging, transfer, webapp/relay, logs,
  portal/cloud, curator, learning graph and SSH ownership routes are not ported.
  Memory-provider status/selection/config/reset routes are ported
  (`GET /api/memory`, `PUT /api/memory/provider`, `POST /api/memory/reset`,
  `GET/PUT /api/memory/providers/{name}/config`); the provider dependency
  setup POST and OAuth routes remain gaps (see `docs/parity/MEMORY_PROVIDERS_PARITY.md`).
  `/api/cron/fire` is allowlisted as public on the
  dashboard surface; the gateway API server owns the real NAS-JWT-authenticated
  handler (see `API_SERVER_PARITY.md`), and dashboard cron UI/forwarders are
  not ported.
- **UI scope**: the embedded client is intentionally lightweight vanilla
  JS/CSS rather than a port of the React `web/` SPA; it does not implement
  theming, i18n, plugin tabs, keyboard shortcuts, attachments/uploads, approvals,
  session search, full config editing or the `/api/events` sidebar feed.
