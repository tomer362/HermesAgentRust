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
  (30 s single-use in-memory ticket with TTL cap).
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
- **Chat streaming**: `POST /api/sessions/{id}/chat/stream` emits named SSE
  events (`run.started`, `message.started`, `assistant.delta`,
  `tool.started`, `tool.completed`, `approval.request`, `assistant.completed`,
  `run.completed`/`error`, `done`) through the existing runtime turn loop and
  session store, with 10 s keepalives, cancellation on disconnect, and the
  existing concurrency-slot limit. Turns stamp `source=api_server`.
- **Models / providers**: `GET /api/model/options` (also `/api/providers` and
  `/api/models`): canonical provider catalog with curated models, credential
  presence, current flags, configured custom providers and a saved-current-route
  fallback; `GET /api/model/recommended-default`.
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
  external asset or network fetch.

## Explicit gaps / bounded behavior

- **Single deployment-token provider**: no OAuth/OIDC/PKCE/portal flow, refresh
  tokens, password multi-user store, native-app loopback PKCE exchange, native
  HTTP profile binding, Webapp sign-in binding, or plugin auth providers.
  `/auth/login` and `/api/auth/providers` present only the bounded
  `session-token` provider.
- **No WebSocket chat endpoint**: `/api/ws`, `/api/pub`, `/api/events`,
  `/api/pty`, `/api/console` and the embedded-TUI PTY are not ported.
  `/api/auth/ws-ticket` mints and stores 30 s single-use tickets, but no WebSocket
  route consumes them yet. Live dashboard chat uses SSE with cookie/origin
  protections instead.
- **One profile per listener**: no `?profile=` switching; the dashboard reads and
  writes the profile served by this gateway only.
- **Session mutations**: no create/fork/delete/rename/archive/pin/patch/import/
  prune/bulk-delete/export/search/timeline/around endpoints. Chat routes accept a
  new session id and auto-create it (upstream requires an existing row first).
  Compression-chain projection, hidden/child lineage rules, newest-descendant
  resolution, active-session lease guards and lifecycle maintenance are not
  ported.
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
  metadata, models.dev merge, model assignment writes (`/api/model/set`), or
  auxiliary/MoA slot editing.
- **Config / env writes**: read-only. No `PUT /api/config`, raw YAML editing,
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
  ops/diagnostics, profiles, git, memory providers, messaging, transfer,
  webapp/relay, logs, portal/cloud, curator, learning graph and SSH ownership
  routes are not ported. `/api/cron/fire` is allowlisted as public but has no
  route/handler in this port.
- **UI scope**: the embedded client is intentionally lightweight vanilla
  JS/CSS rather than a port of the React `web/` SPA; it does not implement
  theming, i18n, plugin tabs, keyboard shortcuts, attachments/uploads, approvals,
  session search or config editing.
