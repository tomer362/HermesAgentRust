# Web dashboard parity notes and explicit gaps

Upstream sources: `hermes_cli/web_routers/` (`status.py`, `sessions.py`,
`chat_ws.py`, `models.py`, `config_env.py`, `tools.py`, `skills.py`,
`dashboard_ui.py`, `ops.py`, `analytics.py`, `actions.py`, `git.py`,
`memory_providers.py`), `hermes_cli/dashboard_auth/` (`cookies.py`,
`token_auth.py`, `middleware.py`, `routes.py`, `public_paths.py`,
`ws_tickets.py`), `web/src/*`, the `doctor`/`security`/`debug`/`logs`/`egress`
CLI surfaces, and the session routes in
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
  `/api/cron/fire`) plus `/`, `/login`, `/assets/*`, `/favicon.*`,
  `/dashboard-plugins/*` (the browser-asset allowlist route is public by design
  like upstream; the host guard still applies and the suffix allowlist blocks
  backend source files), auth bootstrap routes, and `/api/auth/providers`.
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
- **OAuth/OIDC login**: when the self-hosted provider is configured under
  `dashboard.oauth.self_hosted` in the profile `config.yaml` (`issuer`,
  `client_id`, optional `client_secret`, `scopes`) or via the
  `HERMES_DASHBOARD_OIDC_*` environment overrides (environment values win over
  config), `GET /auth/login?provider=self-hosted` discovers
  `{issuer}/.well-known/openid-configuration` (https or loopback http, origin +
  advertised issuer pinned), generates S256 PKCE + state + nonce in an
  HttpOnly 10 min `hermes_session_pkce` cookie (`SameSite=None; Secure` under
  HTTPS), and redirects to the advertised authorization endpoint.
  `GET /auth/callback` validates the cookie/state/expiry, exchanges the code at
  the token endpoint with `code_verifier` (optional confidential-client Basic
  or `client_secret_post`), validates ID-token `iss`/`aud`/`exp`/`nbf`/`iat`/
  `nonce` and RS256/384/512, PS256/384/512 and ES256/384 signatures against the
  discovered JWKS when advertised, fetches `userinfo_endpoint` with the access
  token to map `sub`/`email`/`name`/`org_id`/`groups` (ID-token claims as
  fallback; sub must agree), then mints the existing opaque
  `hermes_session_at` cookie and `/api/auth/me` reports the mapped identity.
  Completed callbacks are remembered for 120 s by a digest of `state` (1024
  entry cap) so a repeated browser tab redirects to the original landing page
  without redeeming the provider code again. `GET /auth/native/authorize`
  starts the RFC 8252 loopback+PKCE flow (canonical `127.0.0.1`/`[::1]`
  redirect URI, S256 challenge), the callback returns a one-time gateway code
  to the loopback URI without setting cookies, `POST /auth/native/token`
  redeems code + verifier for a bearer dashboard session (code consumed on
  every path), and `POST /auth/native/refresh` rotates a native refresh token
  (401 `session_expired` / 503 when unreachable). `/auth/login` without a
  provider (or with the token provider) redirects to `/login` so the page lists
  the interactive providers; the `oidc` alias is accepted;
  `/api/auth/providers` and `/api/status` advertise the provider when
  configured. `/auth/logout` revokes the refresh token at the discovered
  `revocation_endpoint` best-effort, clears session + PKCE cookies, and revokes
  the in-memory session.`
- **Status / metadata**: `GET /api/status` (version, gateway state, auth shape,
  active-session count, components; host paths/PID only on loopback, matching
  upstream's gated withholding), `GET /api/health`, `GET /api/config/defaults`,
  `GET /api/config/schema`, `GET /api/model/info`, `GET /api/dashboard/themes`,
  `GET /api/dashboard/plugins`.
- **Sessions**: `GET /api/sessions` (limit/offset/order/archived/source/
  sources/exclude_sources/cwd_prefix/title/pinned/min_messages/include_children/
  include_subagents/include_hidden/full filters, compression-chain collapse to
  the live tip, pinned backfill, `sessions` + `data` + `total` + `storage`; a
  malformed/uninitialized store answers the structured `state_db_corrupt` 503),
  `GET /api/sessions/stats`, `GET /api/sessions/{id}` (exact id, title or unique
  prefix resolution; both top-level row and `session` object),
  `GET /api/sessions/{id}/messages` (limit/offset/order/include_compacted/
  inline_images validation, normalized stored `Message` rows, compression
  lineage, pagination envelope), `POST /api/sessions/{id}/chat` synchronous
  completion, and `GET /api/sessions/search` (id prefix/substring first, FTS5
  content matches, title backfill, source filters, compression-lineage dedupe
  and live-tip projection).
- **Session mutations**: dashboard-authenticated `POST /api/sessions` (create),
  `PATCH /api/sessions/{id}` (rename/title, pin, archive, hidden, unread,
  end_reason), `DELETE /api/sessions/{id}`, `POST /api/sessions/{id}/fork`,
  `POST /api/sessions/{id}/model` (session model lock), `GET
  /api/sessions/{id}/export` (session metadata + full message transcript),
  and `GET /api/sessions/{id}/status` (derived lifecycle/status projection).
  Dashboard requests reuse the same bounded SQLite session-resource rules as
  the API-key gateway routes (title conflict validation, deleted-id tombstone
  fence, orphaned children, on-disk `session_<id>.json` / `request_dump_*` /
  `gateway_routes.json` cleanup) and resolve exact id / title / unique prefix
  targets. Gateway API-key callers keep the existing `/api/sessions` behavior.
- **Session depth / maintenance**: `GET /api/sessions/{id}/mutation-snapshot`
  reports the persisted `runtime_revision` / `runtime_generation` (absent ids
  are revision 0); `PATCH` and `DELETE` accept `request_id` +
  `expected_revision` (+ optional `expected_generation`) and replay an exact
  stored receipt, refuse a conflicting digest (`admission_conflict`), stale
  revision (`revision_conflict`) or generation (`stale_generation`), while
  identity-less dashboard writes remain accepted for existing clients.
  Receipts carry the store-wide `runtime_epoch` (`runtime_epoch` table, bumped
  by the gateway boot/owner acquisition; offline writes use epoch 0); a
  takeover fences old receipts with `409 stale_epoch` and mutation results
  report `authority_epoch`.
  `DELETE` takes the whole compression/delegate target walk, returns
  `deleted_ids`, answers `already_absent` for a genuinely absent id, and obeys
  active turn leases (`409 session_busy`). `POST /api/sessions/bulk-delete`
  (500-id cap, whole compression chain, `skipped_active`), `GET
  /api/sessions/empty/count`, `DELETE /api/sessions/empty`, `POST
  /api/sessions/owner-backfill`, `POST /api/sessions/import` (25 MiB route cap,
  structured per-entry validation, tombstone refusal, skipped-existing,
  duplicate/parent-cycle handling, revision receipt), `POST
  /api/sessions/prune` (dry-run preview with `matched`/`skipped_open`/bounds and
  destructive run, attribute filters, pinned spare, whole-lineage pruning,
  active-lease skip), and `GET /api/sessions/{id}/latest-descendant` (cycle-safe
  continuation walk excluding branch/delegate/reset/tool children) are ported.
  Chat routes now require an existing session row (create one first), acquire a
  bounded SQLite turn lease for the turn, and dashboard SSE chat registers a
  durable run status row pollable through `GET /v1/runs/{run_id}` (API-key/room
  auth) and recoverable as `interrupted` after an owner restart.
- **Message / timeline projections**: `GET /api/sessions/{id}/messages`,
  `GET /api/sessions/{id}/timeline` (human prompts only, 500-row page, stable
  first-row cursor, `total`/`has_more`/`next_cursor`) and `GET
  /api/sessions/{id}/messages/around` (bounded 120-row display jump anchored at
  a visible prompt) share the display projection: compaction handoff
  replacement/hiding, untyped `[System:` scaffold hiding, steer-marker and
  withheld-prompt `display_content`, failed-turn typing, bridge
  `tool_call_labels` (`tool_search`/`tool_describe`/`tool_call`),
  `inline_images=false` image stripping via `[image]`, and display-row
  dedupe/ordering across active/compaction-archived rows.
- **Chat streaming**: `POST /api/sessions/{id}/chat/stream` emits named SSE
  events (`run.started`, `message.started`, `assistant.delta`,
  `tool.started`, `tool.completed`/`tool.failed`, `approval.request`,
  `clarify.request`, `assistant.completed`, `run.completed`/`run.failed`/
  `run.cancelled`, `error`, `done`) through the shared session runtime turn loop
  and session store, with 10 s keepalives, cancellation on disconnect, and the
  existing concurrency-slot limit. Turns stamp `source=api_server`. See
  `docs/parity/DASHBOARD_CHAT_RUNTIME_PARITY.md` for the chat runtime depth slice:
  route/provider/model selection, `model_options` reasoning/service-tier overrides,
  model-lock reuse, approval/clarify answer endpoints, durable run events/transcript
  and buffered/stream idempotency.
- **WebSocket chat (`/api/ws`)**: upgrades authenticate with a single-use
  ticket from `POST /api/auth/ws-ticket` offered as `?ticket=` or in the
  `hermes-gateway-ticket.<ticket>` subprotocol (selecting the public
  `hermes-gateway` protocol), or with `?token=` deployment token / bearer /
  session cookie fallback, or `?internal=` process-lifetime credential for
  server-spawned TUI children. Tickets can be minted for one socket
  (`?socket=gateway|ws|pty|console|pub|events`) and the served profile
  (`?profile=`), and cookie-session tickets stop working after logout; open
  sockets admitted by a cookie session close with 4401 when that session logs
  out; a background reaper also cancels sockets whose cookie session reaches
  expiry (4401). `close_on_disconnect` sessions are reaped when their last
  subscribing peer disconnects (running turns cancelled, pending requests
  withdrawn, replay ring forgotten). `?profile=` on the shared socket routes
  accepts only the served profile
  (403 `profile_scope_mismatch` otherwise). The socket is bridged to the
  existing `hermes-rpc` JSON-RPC dispatcher (`gateway.ready`, `session.create`,
  `session.resume`, `prompt.submit` streaming `message.start`/`message.delta`/
  `message.complete`, `session.events.since` replay, stop/steer, approvals),
  with 16 MiB frame cap, bounded per-connection mailbox, bounded replay ring,
  and a 64-session live-session cap that evicts idle unsubscribed sessions or
  refuses with `SESSION_BUSY`. 32 concurrent dashboard WS connections max.
- **WebSocket ACP relay (`/api/acp`, `GET /api/acp/sessions`)**: ticket socket scoping `acp`
  (single-use ticket or deployment token/cookie/bearer, served profile only), 16-connection
  cap, `/api/acp/sessions` dashboard-gated relay snapshot, `session/update` broadcast,
  `lastSeenSeq` replay / `session/replay_gap`, multi-viewer attach/detach, `session/ended`
  notification and validated/fingerprinted editor `mcpServers` (see
  `docs/parity/ACP_SERVER_PARITY.md`).
- **WebSocket event channels (`/api/pub`, `/api/events`)**: same ticket /
  token / cookie / bearer auth gate and host guard, socket/profile ticket
  scoping and logout revocation; `/api/pub` also accepts the internal
  credential used by PTY children, while `/api/events` does not. `?channel=`
  must match `A-Za-z0-9._-` (1-128 chars). `/api/pub` accepts bounded
  text/binary frames (1 MiB) and fans them out over `/api/events` subscribers
  on the same channel (bounded 64-frame broadcast buffer, 256 channels, 64
  subscribers/channel, 32 concurrent sidecar sockets; slow subscribers receive
  a `lagged` JSON frame). Channels are cleaned up when their last subscriber
  leaves. An injectable `EventRelay` seam forwards published frames to peer
  gateways (`deliver_relayed_event` fans out locally without re-forwarding, so
  a relay mesh cannot loop); the default listener remains process-local.
- **Workspace picker (`GET /api/chat/workspaces`)**: authenticated profile-
  scoped listing of the profile's `projects.db` projects/folders, cached
  `discovered_repos` merged with session-derived git roots (distinct archived-
  filtered session cwds mapped to their common repo root with session counts/
  last activity), plus `default_cwd`, `home` and `scan_enabled`. `scan=1` walks
  configured `desktop.repo_scan_roots` (bounded depth/visited/repo caps, hidden
  and `node_modules` pruning, excludes) and replaces or merges the discovery
  cache. `?cwd=` on `/api/pty` is validated through the same picker
  (`~`/relative expansion, missing paths fail closed 400).
- **WebSocket PTY (`/api/pty`)**: same ticket/cookie/bearer auth gate plus
  profile scope (`?profile=`, sibling directories supported for spawned
  children via `HERMES_HOME`); bridges the injectable local `hermes-exec` PTY
  runner to binary output frames and text/binary input, consumes
  `\x1b[RESIZE:cols;rows]` and JSON `resize`/`cancel`/`input` controls,
  optional `?command=` (default interactive shell), validated `?cwd=`, initial
  `?cols=`/`?rows=` dimensions (clamped, wired to the PTY size query responder),
  caps frames (128 KiB), input (64 KiB), output (4 MiB) and concurrent
  terminals (4). Keep-alive connections (`?attach=token`) register a PTY in a
  bounded registry (16 sessions, 30 min detached TTL, 1 MiB xterm replay ring,
  background reaper tick plus lazy attach/eviction/shutdown reaping,
  active-sessions lease holder-pid orphan scan), replay buffered output on
  reattach (slow-link replay send timeouts halve the replay window down to
  16 KiB), force a TUI redraw (`\x0c`) on reuse,
  supersede old viewers with 4409, close stalled viewers 1001 / stalled input
  1013, close child EOF 4410, serialize input writes so a takeover never kills
  the replacement viewer, and kill the process group on legacy disconnect,
  registry eviction or shutdown. `?channel=` allocates a per-channel active-
  session marker file (`HERMES_TUI_ACTIVE_SESSION_FILE`, reused across
  reconnects, `fresh=1` clears stale state, cleanup on PTY close), sends the
  implicit `{"type":"resume"}` control frame, and passes
  `HERMES_TUI_SIDECAR_URL` (`/api/pub`) + `HERMES_TUI_GATEWAY_URL`
  (`/api/ws`) + `HERMES_PTY_HOST=dashboard`. The Rust TUI writes the active
  session marker and mirrors gateway event frames to the sidecar URL.
- **WebSocket console (`/api/console`)**: same auth gate plus profile scope
  (`?profile=`, ready frame names the requested profile); curated
  `HermesConsoleEngine` subset (`help`, `history`, `clear`, `exit`/`quit`,
  `status`, `version`, `doctor`, `profile`, `config show`/`path`/`set`,
  `sessions list`/`stats`/`rename`/`optimize`/`repair` (`--check-only`/
  `--no-backup`), `cron list`/`status`/`pause`/`resume`/`run`, `logs`),
  confirmation flow for mutating commands (`confirm_required`/matching
  `confirm`/`cancel`), upstream clear and exit statuses/close, blocked
  interactive/destructive commands, output cap and redaction. Non-Hermes-curated lines fall back to the injectable terminal
  runner (preserving the previous shell console behavior), with 60 s timeout,
  4 KiB command cap, 50k output-char cap and per-connection cancellation.
  4 concurrent consoles.
- **Models / providers**: `GET /api/model/options` (also `/api/providers` and
  `/api/models`): canonical provider catalog with curated models, credential
  presence resolved through the profile's layered `.env` (`ProfileEnv`) plus
  the process environment, current flags, configured custom providers and a
  saved-current-route fallback; `GET /api/model/recommended-default`.
  `POST /api/model/set` supports the `main` scope only: it atomically updates
  `model.default`, `model.provider` and `model.base_url` in `config.yaml`
  (comment-preserving dotted edits; rejects `api_key` writes and auxiliary
  slots).
- **Config / env read + write**: `GET /api/config` strips top-level `_` keys,
  flattens the model section like upstream `_normalize_config_for_web`, masks
  credential-shaped keys to `***` while preserving `${VAR}` placeholders, and
  passes string values through `hermes_tools::redact::redact_sensitive_text`.
  `PUT /api/config` accepts a partial `{"config": {...}}` object (or `?dry_run=1`
  / `{"dry_run": true}` for validation-only preview), rejects internal `_` keys,
  redacted previews and literal credential writes (placeholders `${VAR}` stay
  allowed), type-checks known schema leaves, preserves omitted keys and comments,
  handles the flattened `model` / `model_context_length` fields without dropping
  provider/base_url, and atomically replaces `config.yaml` under the shared
  in-process state-write lock. `GET /api/env` returns the `OPTIONAL_ENV_VARS`
  catalog plus custom profile `.env` rows with `is_set` booleans and
  `«redacted-secret»` previews only; `PUT /api/env` validates the identifier,
  enforces the full launch-only/subprocess managed-key denylist, rejects redacted
  previews, and atomically writes the profile `.env`; `DELETE /api/env` removes one
  key (404 when absent); `POST /api/env/reveal` returns one real profile-`.env`
  value only (never the process environment), rate-limited to 5 attempts / 30 s
  with `env_reveal` audit entries that never include the value.
- **Tools / skills**: `GET /api/tools/toolsets` (ported registry toolsets,
  tool names, api_server platform enablement), `PUT /api/tools/toolsets/{name}`
  (enable/disable via the comment-preserving `platform_toolsets.<platform>` list;
  default `api_server`, optional `platform` body/query, composite meta names
  expanded, unknown toolsets 400), `GET /api/tools/terminal/backends` and
  `PUT /api/tools/terminal/backend` (persists `terminal.backend`).
  `GET /api/skills` (all local profile skills including disabled with `enabled`/
  `locked`/`usage`/`provenance` fields), `GET /api/skills/content?name=...`
  (raw SKILL.md readable even while disabled), `POST /api/skills`,
  `PUT /api/skills/content` and `DELETE /api/skills/{name}` (also
  `DELETE /api/skills?name=...`) through the existing `skill_manage` guard/scanner
  and comment/atomic writer seam (dashboard authentication bypasses only the
  interactive write-approval staging gate), `PUT /api/skills/toggle` (global or
  platform-scoped `skills.disabled` / `skills.platform_disabled.<platform>` with
  the essential `hermes-agent` guard), and shared trust/tap management:
  `GET/PUT/DELETE /api/skills/trust` for `skills.trusted_project_dirs` and
  `GET/POST/DELETE /api/skills/taps` for `skills/.hub/taps.json`.
- **Dashboard themes / fonts / extensions**: `GET /api/dashboard/themes` merges
  the built-in theme names with normalized user themes from
  `<profile>/dashboard-themes/*.yaml` (and the host state root's theme directory;
  palette layers, typography/layout defaults, layout variants, color overrides,
  assets, component styles and the 32 KiB customCSS cap; malformed/oversized
  files are skipped). `PUT /api/dashboard/theme`, `GET/PUT /api/dashboard/font`
  persist `dashboard.theme` / `dashboard.font` comment-preservingly (unknown font
  ids coerce to `theme`), with `?profile=` sibling scope. Dashboard extension
  plugins are discovered from each plugin's `dashboard/manifest.json` across
  profile/root user plugin roots (and opt-in project plugins); `GET
  /api/dashboard/plugins` lists consented, non-hidden tabs with tab/slots/entry
  metadata stripped of internal fields, `POST
  /api/dashboard/plugins/{name}/visibility` persists `dashboard.hidden_plugins`,
  and `GET /dashboard-plugins/{plugin_name}/{*file_path}` (plus the
  `/dashboard-plugins/@{profile}/...` prefix form) serves only the browser-asset
  suffix allowlist from consented plugins with canonical path confinement and
  traversal blocking. `/api/dashboard/plugins/hub` now reports
  `dashboard_plugins_supported: true` and `orphan_dashboard_plugins`; rescan adds
  `dashboard_count`. See `docs/parity/DASHBOARD_ROUTES_DEPTH_PARITY.md`.
- **Cron UI / blueprints**: dashboard-authenticated `GET/POST /api/cron/jobs`,
  `GET/PUT/DELETE /api/cron/jobs/{job_id}`, `GET /api/cron/jobs/{job_id}/runs`,
  `POST /api/cron/jobs/{job_id}/{pause,resume,trigger,cancel}`, `GET
  /api/cron/delivery-targets`, `GET /api/cron/blueprints` and `POST
  /api/cron/blueprints/instantiate`; slice 6 adds paused-trigger resume, live-claim 409
  conflict refusal and occurrence-reconciled run history (ledger outcomes/cancellation
  reasons folded into cron sessions, output docs paired with attempts, metadata rows for
  terminal attempts). `GET /api/cron/jobs` defaults to
  `profile=all` and aggregates/dedupes across local profiles (default wins);
  item routes honor an explicit profile hint and locate the owning profile,
  annotating rows with `profile`/`profile_name`/`hermes_home`/
  `is_default_profile`. Create/update validate repeat forms, prompt scanning,
  profile `scripts/` sandbox paths, no-agent/agent mode requirements,
  context_from references, skills/list shapes, updatable-field allowlist and the
  zero-tool allowlist guard; pause maps finished jobs to 409. Delivery targets
  merge `local`, gateway-configured/env-connected platforms (home-channel
  presence) and `bot_chat:<profile>` rows. The built-in blueprint catalog ships
  form schema, prefill, schedule humanization, slash/deep-link values and
  validated instantiation. The gateway API server keeps the real
  NAS-JWT-authenticated `/api/cron/fire` handler (the dashboard route remains
  allowlisted public).
- **Raw config / credential lifecycle**: `GET /api/config/raw` returns raw
  `config.yaml` plus its resolved literal path (`?profile=` sibling scope);
  `PUT /api/config/raw` validates a YAML mapping, refuses administrator-managed
  keys, and atomically replaces the whole document. `PUT /api/env` rotates
  matching `config.yaml` literal credential mirrors (`model.api_key`/`api`,
  `auxiliary.*.api_key`/`api`, `custom_providers` object/array entries,
  `providers.<id>.api_key`) and returns `config_updates`; `DELETE /api/env`
  scrubs those mirrors and removes env-seeded `auth.json` `credential_pool`
  entries (`source=env:<KEY>`) while preserving other credential sources,
  returning `config_scrubbed`/`pool_pruned`/`providers`.
- **Profile-scoped logs / ops / analytics**: `GET /api/logs`, `/api/logs/files`,
  `/api/insights`, `/api/analytics/usage`, `/api/analytics/models`,
  `/api/ops/health`, `/api/ops/debug-info`, `/api/security/status`,
  `/api/egress/status`, `/api/ops/checkpoints` and the ops action POSTs accept
  `?profile=<sibling>` (unknown profiles answer the scope 404) and read/run
  against that profile's directory/store. Export (`logs` include redaction
  unchanged).
- **Git mutations**: authenticated `POST /api/git/review/stage`,
  `/api/git/review/unstage`, `/api/git/review/revert`,
  `/api/git/review/commit`, `/api/git/review/push`,
  `/api/git/worktree/add`, `/api/git/worktree/remove` and
  `/api/git/branch/switch` complement the read routes. Arguments go directly to
  git without a shell (prompts disabled), commit identities are probed via
  `git var` and passed through env, worktree paths must be registered and the
  main worktree is refused, plain folders initialize with an empty root commit,
  and `?profile=` guards refuse mutations whose repository lives inside another
  Hermes profile's directory. Slice 4 adds bounded `gh` flows through the injectable
  `GhRunner` seam: `GET /api/git/gh-auth` (5 min cache + `refresh`),
  `GET /api/git/review/ship-info`, `POST /api/git/review/pr-list` (branch/number
  GraphQL chunks, own-repo filter) and `POST /api/git/review/create-pr`
  (best-effort push + `gh pr create --fill`, bounded stderr tail); see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE4_PARITY.md`.
- **Profile previews / fan-out**: `GET /api/profiles/sessions` aggregates
  read-only session listings across all local profiles (`profile=all` default,
  or one profile) with limit/offset/archived/order/source/sources/
  exclude_sources/min_messages/full filters, per-profile totals, bounded pinned
  backfill and per-profile `errors`/`storage` instead of one broken store
  failing the response. `GET /api/profiles/projects/tree` builds a bounded
  all-profile project preview tree grouped by workspace/cwd with
  `previewSessions`, session counts, token/cost totals and `scoped_session_ids`
  (no disk repo discovery or `projects.db` declared-project metadata).

- **Profile administration**: `GET /api/profiles` lists profiles with model/
  provider, `.env`/skill counts and metadata; `POST /api/profiles` creates fresh
  profiles or clones (`clone_from`, `clone_all`, `clone_from_default`,
  `no_skills`, `description`) via the existing staging create/clone API;
  `GET/POST /api/profiles/active` reads and updates the sticky active marker
  without retargeting the running listener; `PATCH /api/profiles/{name}` renames
  a named profile (stops its gateway, retargets active, refuses collisions and
  the served profile) or sets `display_name` for `default`; `GET/PUT /api/profiles/{name}/soul`
  reads/writes SOUL.md atomically (preserving mode, stripping a UTF-8 BOM on read); `PUT /api/profiles/{name}/description`
  writes user-authored metadata; `POST /api/profiles/{name}/export`,
  `POST /api/profiles/import` and `GET /api/profiles/{name}/desktop-overlay`
  round-trip portable archives (credential exclusion + scrub, staged safe
  extraction, optional desktop.json overlay); `DELETE /api/profiles/{name}` removes a
  named profile (stops its gateway, retargets the active marker to `default`) with
  destructive guards refusing `default` (400) and the profile currently served by
  this dashboard (409), plus a side-effect-free preview via `?dry_run=1` /
  `{"dry_run": true}`. `POST /api/profiles` also accepts `dry_run` for create/clone
validation. See `docs/parity/PROFILE_CONFIG_DEPTH_PARITY.md` for the full lifecycle notes.
- **Ops / health diagnostics / actions**: `GET /api/ops/health` returns an
  authenticated check/count summary (config/env presence, sessions store, logs,
  skills, plugins, memory provider, egress, local security posture) with forced
  redaction and no config/env values. `POST /api/ops/doctor`,
  `/api/ops/security-audit`, `/api/ops/prompt-size`, `/api/ops/dump` and
  `/api/ops/config-migrate` run bounded local work through a per-dashboard
  action store (one active record per action name, at most 16 retained actions,
  400 lines / 2000 chars per line, all redacted) and record `ops_action` audit
  entries; `GET /api/actions/{name}/status?lines=N` reports running/exit code/
  bounded output for known actions (unknown/invalid names 404/400).
  `GET /api/ops/checkpoints` is a read-only bounded inventory of the checkpoint
  shadow store. `GET /api/ops/debug-info` returns a redacted support snapshot
  (versions, config/env key names only, plugin/memory/log/security summaries).
  `POST /api/ops/debug-share` requires `consent: true` (400 otherwise) and
  answers 501 because paste upload is not ported. `GET /api/security/status`
  reports the advisory catalog/acknowledgements, security config flags, vault
  metadata, enabled secret sources, local pinned-component inventory (plugin
  requirements/pyproject pins + pinned MCP npx/uvx servers) and egress posture.
  `GET /api/egress/status` shares the `hermes_config::egress` status with the CLI
  `/status` line and returns a structured payload with masked token previews
  (`tokens_included: false`).
- **Logs viewer**: `GET /api/logs` supports the known profile log names
  (`agent`, `errors`, `gateway`, `gui`, `desktop`, `update`, `handoff`, `mcp`),
  `lines` (clamped 1-500), `level`, `component`, `since` (`1h`/`30m`/`2d` style)
  and case-insensitive `search`; tail reads are chunked for files over 1 MiB,
  level/component/since filters carry over unstamped continuation lines, unknown
  file/level/component/since and overlong search fail 400, missing files answer
  an empty list, and every returned line is secret/URL redacted and bounded.
  `GET /api/logs/files` lists known/rotated logs with sizes and availability;
  `update`/`handoff` resolve from the root home outside a named profile like the
  CLI. Live follow remains CLI-only.
- **Insights / usage analytics**: `GET /api/insights?days=30&source=...` returns
  the core `hermes_sqlite::insights_report` projection (overview, models,
  platforms, tools, skills, activity, top sessions); `days` is validated 1-365
  (400 otherwise) and `source` is bounded to 64 chars. `GET /api/analytics/usage`
  and `GET /api/analytics/models` expose the same report as bounded usage/model
  summaries with totals and `period_days`. Corrupt/unavailable session stores
  answer a structured 503 `{"detail":{"error":"state_db_corrupt",...}}` without
  mutating the file.
- **Git safe reads**: authenticated read-only routes
  `GET /api/git/status`, `/api/git/worktrees`, `/api/git/branches`,
  `/api/git/base-branches`, `/api/git/review/list` (`uncommitted|branch|lastTurn`
  + `base`), `/api/git/review/diff` (`file`/`scope`/`base`/`staged`),
  `/api/git/file-diff`, `/api/git/review/rev-parse` and
  `/api/git/review/commit-context`. `path` supports `~`/relative expansion and
  existing directories are canonicalized; `file` query parameters are confined
  inside the repository (NUL/`..`/symlink escapes and option-shaped refs fail
  400); git is invoked directly without a shell, with prompts disabled and
  optional locks off; non-repo status is JSON `null`. Mutating git routes and the
  slice-4 `gh` auth/ship-info/PR routes are ported (bounded; no interactive gh
  login or command timeout).
- **Skills lock / plugin status / memory setup status**: `PUT /api/skills/lock`
  (`{"name","locked"}`) validates the skill through the catalog and persists the
  lock keyed by the skill's directory name in `skills/.usage.json` via
  `hermes_tools::skill_usage::set_locked` (unknown 404, missing bool 400, corrupt
  sidecar 500); `GET /api/skills` now maps locked by directory and usage as
  `activity_count`. `GET /api/dashboard/plugins/hub`,
  `/api/dashboard/plugins/rescan` and `/api/dashboard/plugins/catalog` expose
  native plugin manifest discovery, `plugins.enabled`/`disabled` runtime status,
  manifest validation/load-order diagnostics, hidden-plugin flags and
  memory-provider options without leaking declared env values.
  `POST /api/memory/providers/{name}/setup` runs declared manifest
  `external_dependencies` check/install/verify commands through an injectable
  runner (fake-runner bounded tests; pip deps report `pip`/`not_run`; no declared
  steps remains `no_declared_steps`/`executed: false`), persists optional legacy
  values when a provider is registered, and refuses values without a registered
  provider (400). `GET/POST /api/memory/providers/{name}/oauth/{status,start}`
  expose the injectable provider OAuth seam (default 404 unsupported); memory
  config routes support `storage=provider` reads/writes and legacy
  `get_config_schema()` panels through the dashboard provider registry, and
  `/api/config/schema` exposes dynamic `memory.provider` options; profile
  create/rename invoke registered provider lifecycle hooks with profile secrets.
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

- **Managed-root files / tickets / media proxy (slice 4)**: `GET/DELETE /api/files`,
  `GET /api/files/read`, `GET /api/files/download`, `GET`/`HEAD /api/files/stream`
  (Range-aware inline media), `POST /api/files/upload`, `POST /api/files/upload-stream`,
  `POST /api/files/mkdir` and `POST /api/files/ticket` implement the bounded host-local
  managed-root browser under `HERMES_DASHBOARD_FILES_ROOT` (or home by default) with
  canonical containment, sensitive-path denial, 100 MiB cap, broken-symlink placeholders
  and in-memory path/query-bound download/stream tickets admitted by the dashboard gate
  for GET/HEAD `/api/fs/download` and `/api/files/stream`. `GET /api/media/proxy` fetches
  allowlisted image CDNs (`fal.*`, `storage.googleapis.com`) through an injectable
  `MediaProxyFetcher` seam with redirect allowlist and 25 MiB cap. No SSH workspace,
  Docker/session sandbox translation, live-SQLite 409 admission, browser-credential
  ticket generations or multi-range responses; slice 6 adds session-bound `/api/fs/*`
  relative paths, read-data-url ETag/`304` validators, single-range `/api/fs/download`,
  managed text charset headers, expanded credential-store denylist + symlink-chain/NT-namespace
  write guards, `*.fal.run` media-proxy allowlisting and clipboard-upload deleted-profile
  cleanup; see `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE4_PARITY.md` and
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE6_PARITY.md`.

## Explicit gaps / bounded behavior

- **OIDC limits**: one self-hosted provider (`dashboard.oauth.self_hosted`
  config-file merge with `HERMES_DASHBOARD_OIDC_*` overrides; no plugin
  provider registry, portal/Nous device-code flow, password provider alongside
  OIDC, native HTTP profile binding, or Webapp sign-in binding). ID-token
  signature verification supports RS256/384/512, PS256/384/512 and ES256/384
  via JWKS (ES512/P-521 is not supported by the ring backend; HS* is rejected).
  If discovery omits `jwks_uri` the port requires `userinfo_endpoint` and
  validates claims there instead of a signature (a deliberate bounded fallback
  for loopback IdPs). No auth body-limit middleware, public-host redirect,
  refresh single-flight/replay cache, proactive background refresh, or
  private-launch refusal. Session expiry uses the token `expires_in` capped at
  12 h; expired cookie sessions refresh once per request through the OIDC
  provider and WebSocket upgrades still reject an expired record (open sockets
  are reaped at expiry).
- **WebSocket chat limits**: `/api/ws` always uses the in-process `hermes-rpc`
  profile backend (`source=tui`, `tui_gateway` method surface) rather than the
  dashboard's SSE runtime path, so `?profile=` scoping accepts only the served
  profile and tickets bound to a sibling profile fail closed. Host-terminal /
  audio socket routes (and their own-ticket refusal rules) are not ported;
  `/api/pub`/`/api/events` have an injectable cross-gateway relay seam but no
  built-in network relay transport. Failure before upgrade returns HTTP
  401/403 rather than Starlette's pre-accept close codes. Logout revocation
  tracks sockets admitted directly or via tickets minted under a cookie session
  and open sockets are reaped at cookie expiry; it does not model the Webapp
  browser-credential generation rotation flow. `/api/ws` closes on
  logout/peer teardown, drains pending RPC work, and reaps
  `close_on_disconnect` sessions when their last subscribing peer disconnects.
  See `docs/parity/DASHBOARD_PTY_RELAY_PARITY.md` for the full bounded notes.
- **PTY/console/workspace limits**: `/api/pty` still launches the local
  shell/`?command=` rather than the Node `hermes --tui` child; keep-alive
  sessions have a background reaper tick plus lazy attach/eviction/shutdown
  reaping and a detached-lease holder-pid scan (`runtime/active_sessions.json`
  plus `/proc`/`ps` ancestor walk, no Windows FFI ancestry), replay throttling
  halves the replay window on send timeout (no full slow-link backoff state
  machine) and marker files live in the OS temp directory. `/api/console`
  ports a curated subset of `HermesConsoleEngine` commands and profile scope,
  not the full CLI family registry or in-process agent interrupt scope; unknown
  non-Hermes lines fall back to the local shell runner instead of being
  rejected as unsupported. Workspaces merge cached project/repo rows with
  session-derived git roots and support bounded `scan=1` disk scanning; the
  listener still serves one profile for RPC/chat while console/PTY/workspace
  views may read a sibling profile directory.
- **One profile per listener**: no `?profile=` switching; the dashboard reads and
  writes the profile served by this gateway only. Profile administration routes
  manage the host's profile directory/active marker, but the running listener
  keeps serving its own profile.
- **Session mutation limits**: receipts live in the profile `sessions.sqlite3`
  (`session_mutation_receipts`, with `runtime_epoch` table/epoch column), not
  the gateway authority/state-meta receipt log; there is no WS receipt-fenced
  `session.mutate` operation expansion beyond the existing live-session RPC
  surface, profile-switch rule, simulated-vs-destructive `?profile=` semantics,
  or gateway-owner offline reservation (`?profile=` is ignored). Identity-less
  legacy dashboard PATCH/DELETE remain accepted; import requires a receipt
  identity. `prune` and `bulk-delete` delete rows directly rather than through
  the authority epoch.
  Export still emits the session row plus active/compacted messages in storage
  order rather than upstream's streaming keyset-paged JSON encoder. Active
  leases are SQLite turn leases (300 s TTL, not renewed, no compression-lock/
  worker/turn-admission table) acquired by this process's chat routes; external
  or crashed owners expire by TTL. Newest-descendant follows non-fork parent
  edges with cycle protection.
- **Message projection limits**: commentary history projection
  (`project_history_commentary`/`display_commentary`/`display_reasoning`) and
  some localized tool verbs/previews are simplified; stored-image validation
  covers the chat request multimodal validator and `inline_images=false`
  stripping rather than rejecting every malformed historical image part.
  Message IDs are the local SQLite sequence, timestamps come from the stored
  column/fallback, and timeline display identity is computed in Rust over the
  current session rows rather than the Python durable display index. The
  API-key gateway `/api/sessions/{id}/messages` route keeps its existing wire
  shape; rich projections apply on the dashboard route.
- **Session listing approximations**: `sessions_index` computes compression-tip
  collapse, pinned backfill, hidden/child/subagent filtering and exact totals in
  Rust over the store rows (bounded by page size in the store, not SQL LIMIT
  queries); sorting by `created` uses `started_at` with last-active fallback.
  Corrupt stores return a structured 503 rather than a `{profile: "corrupt"}`
  storage map on a 200 page.
- **Chat runtime limits**: dashboard SSE chat now shares the API-key session runtime's
  model lock/route/provider/model/reasoning/service-tier options, approval/clarify
  events and dashboard-authenticated answer endpoints, durable run status/events and
  `run.completed.messages` transcripts, and buffered/stream idempotency keys. Remaining
  gaps are live-owner bot-chat handoff, the transient-failure re-run lane, durable
  cross-restart or in-flight single-flight stream idempotency, service-tier transport
  beyond chat-completions/codex-responses, and a WS-backed dashboard chat client.
  Streamed dashboard turns expose the clarify tool by default while the API-key route
  keeps its explicit `platform_toolsets.api_server` opt-in. `GET /v1/runs/{run_id}*`
  accepts the API key/room grant as before and now also dashboard bearer/token/cookie
  credentials behind the dashboard CSRF gate.
- **Models**: the canonical catalog + profile custom providers now read an offline
  models.dev disk cache (fixture/local/HTTP source seam, 4 h TTL/failure backoff, provider
  `catalog_provider` aliases, `model_overrides`, capability/context/pricing/alias metadata),
  the curated model-catalog manifest cache (injectable source seam), credential-pool limit
  states and cached account-usage windows (`cache/account_usage.json`), and injectable live
  model-listing probes. `/api/model/options` rows carry metadata/pricing/capabilities/pool/
  usage summaries; `/api/model/info` resolves context/capabilities; `POST /api/model/set`
  supports auxiliary scope (validation/reset) and expensive/data-policy confirmations;
  `GET/PUT /api/model/moa` normalize/validate persisted presets; CLI `hermes model` shows
  cached context/capabilities/pricing. Remaining gaps: no background models.dev/catalog
  refresh or live pricing/usage fetchers (cache/config/manual refresh only), no dynamic
  plugin auxiliary tasks, no MoA interactive CLI configure or privacy-filter runtime, no
  live-session model hot-swap side effects (saved defaults apply to new sessions; per-session
  locks use `/api/sessions/{id}/model`). This slice adds `/api/analytics/models` capability/
  tool-call/folding consistency, provider OAuth/token status and injected device-code flow
  routes, custom-endpoint CRUD/validate/activate/delete routes, `/api/model/set` main switch
  normalization + catalog probing, dynamic host-isolation plugin auxiliary tasks, and
  persisted top-level reasoning/service-tier session lock options. See
  `docs/parity/MODEL_CATALOG_DEPTH_PARITY.md`.
- **Config / env write limits**: raw YAML editing/replacement, theme/font
  persistence, plugin visibility persistence and config-mirror rotation +
  env-seeded `auth.json` pool pruning are ported. Still unported: credential
  suppression/unsuppression markers, provider model-cache clearing on env
  delete, `load_pool()` materialization on env save, raw-editor approval-mode
  live-session broadcast, and full secret lifecycle across OAuth/provider
  stores. Custom endpoint CRUD/validate and provider OAuth/token status routes
  are ported as the bounded slices in
  `docs/parity/MODEL_CATALOG_DEPTH_PARITY.md`. `POST /api/env/reveal` audits to
  `dashboard-auth.log` rather than an app log. `/api/env` catalog provider
  metadata is simplified (provider grouping/category metadata are not derived
  from the unified catalog), and `GET /api/env` keeps its existing
  layered/process resolution behavior for redacted presence rows.
- **Tools / skills limits**: toolset toggles write `platform_toolsets.<platform>` and
  `known_builtin_toolsets.<platform>`, reject platform-restricted toolsets, reconcile
  `agent.disabled_toolsets`, and run the bounded post-setup check/hint hook inline for
  pending install predicates (`post_setup_started`; no background action spawning/status
  route yet). The toolset admin slice also ports `GET /api/tools/toolsets/{name}/config`,
  `PUT .../provider` (including `web.search_backend`/`web.extract_backend` capability
  selection), `PUT .../env` (allowlisted profile `.env` writes), `GET .../models` and
  `PUT .../model` (slice 5 ports built-in FAL/OpenAI/Krea image and FAL/xAI/OpenRouter video
  model catalogs + validated selection and adds the Krea provider row) and
  `POST .../post-setup` (bounded inline hook plus a `tools-post-setup` action record). Still
  unported: full upstream provider/Nous-managed rows, Python plugin provider rows/live media
  catalogs, computer-use permission grants and background CLI post-setup control.
  terminal backend probes still report non-local backends as `needs_setup` without probing
  Docker/SSH/Modal/Daytona.
  Skills lock via `/api/skills/lock` and catalog `locked`/usage (`activity_count`)
  are ported; hub search/install/scan/uninstall, skill prompt-cache invalidation
  and the hub `provenance` classification remain gaps; delete is exposed as
  `/api/skills/{name}` / `?name=` beyond upstream's create/edit/toggle surface.
- **Ops / logs / analytics limits**: ops actions are synchronous bounded local
  computations (no spawned CLI subprocesses, per-action disk logs, PID tracking
  or background queue); `debug-share` refuses upload (501) after consent;
  security audit performs local pinned-component inventory only (no OSV.dev
  network scan or Python venv scan) and doctor reports local checks only (no
  `--fix` actions or advisory ack mutation); backup/import/pairing/checkpoint
  prune routes are ported to bounded slices (import/import-upload and
  open-terminal use injectable seams defaulting to 501). Credential-pool list/add/delete, shell-hook
  list/create/delete with consent recording, curator status/pause/inline-run and
  host identity are ported in the admin slice (`docs/parity/DASHBOARD_ADMIN_ROUTERS_PARITY.md`);
  pool removal records source suppression only (no external source cleanup). `/api/logs` is a bounded tail viewer (no follow,
  no arbitrary directory listing, no root-home `desktop.log` beyond profile
  locations). Logs/ops/analytics accept `?profile=<sibling>`; action status
  records remain process-global keyed by action name. Insights daily usage
  series, per-task auxiliary cost breakdown, per-call route attribution,
  tool-call attribution and model capability metadata are ported;
  `/api/analytics/models` and `/api/analytics/usage` share the folded report.
  Git mutations are bounded (no managed file boundary policies, no `gh
  auth`/ship-info/PR-list/create-pr routes, no network fetch before
  worktree-add base/remote branch resolution, and `git` filter discovery
  hardening is simplified); profile boundary guards cover Hermes profile homes
  only, not arbitrary filesystem confinement.
- **Webhook subscription admin**: `GET /api/webhooks` (redacted route summaries + base URL),
  `POST /api/webhooks` (create/replace with generic default signature pin, explicit
  `generic`/`github`/`gitlab`/`linear` pin validation, stored pin preserved on edit, secret
  surfaced once), `DELETE /api/webhooks/{name}`, `PUT /api/webhooks/{name}/enabled`, and
  `POST /api/webhooks/enable` (writes `platforms.webhook.enabled`). Backed by the shared
  `webhook/subscriptions.rs` ordered atomic 0600 store; `?profile=` selects a sibling profile
  when it exists. Enabling does not spawn a gateway restart (`needs_restart: true`).
- **Profile administration limits**: model pinning (`PUT /api/profiles/{name}/model`),
  wrapper alias creation/removal on rename/import and live multiplexer hot-serving are not
  ported (setup-command/model pinning and a bounded describe-auto outcome plus sidebar slices
  are ported in the remaining-routers slice 2 doc; open-terminal uses an injectable launcher
  seam defaulting to 501 and `POST /api/profiles/sessions/pull-requests` scans tool outputs
  through bounded SQLite chunks in slice 3). Session fan-out, sidebar slices and project
  preview tree are bounded read-only slices without sidebar caching/singleflight, project-tree
  `repos`/lane grouping or declared `projects.db` metadata. Profile create accepts
  `clone_channels`, `sync_imports`, `soul`, `model`/`provider`, `mcp_servers`, `keep_skills`
  and `hub_skills` (hub installs are reported as a warning), but credential mirroring/auth
  sharing remain unported (see `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md`).
  The listener still serves one profile per process.
- **Dashboard plugins / themes**: user theme discovery + theme/font writes,
  dashboard-extension discovery, visibility persistence and
  `/dashboard-plugins/` static asset serving (suffix allowlist, consent,
  traversal guard) are ported. Desktop-plugin root/reconcile/list/read routes are
  ported in the admin slice (`/api/desktop-plugins/*`, see
  `docs/parity/DASHBOARD_ADMIN_ROUTERS_PARITY.md`). Slice 4 adds bounded
  agent-plugin mutations: `POST /api/dashboard/agent-plugins/install` (default
  validated local-directory copy; remote/catalog needs an injected
  `AgentPluginDriver`), `update-all`, `{name}/enable|disable|update`,
  `DELETE /api/dashboard/agent-plugins/{name}` and `activate` (home validation +
  bounded activation summary). Still unported: remote plugin catalog/git
  transport, Python dependency installation, capability re-pin delta waves, the
  plugin scan engine, Python plugin backend loading and `/api/plugins/*` backend
  routes; see `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE4_PARITY.md`.
  Slice 5 ports `/fonts/`, `/fonts-terminal/` and `/ds-assets/` static serving (configured
  web-dist roots, containment + MIME allowlist), active-user-theme bootstrap CSS injection into
  the embedded page, and SPA/API fallback routing; see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE5_PARITY.md`. Slice 6 deepens the
  files/fs/cron/profile surface; see `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE6_PARITY.md`.
  Slice 7 adds the Webapp relay proxy (`/api/relay/*` HTTP + WebSocket) and messaging
  platform runtime-state/auth-posture depth; see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE7_PARITY.md`.
- **Other web routers**: the bounded admin-routers slice ports machine-level UI
  preferences, shared-metrics consent, delegation routing, desktop-plugin
  root/list/read/reconcile, safe host-local `/api/fs/*` routes and clipboard image upload,
  MCP server/catalog CRUD plus the injectable probe seam, toolset provider/env/models/
  model/post-setup actions, credential-pool admin, shell-hook admin, curator controls and
  host identity — see `docs/parity/DASHBOARD_ADMIN_ROUTERS_PARITY.md`. The remaining-routers
  slice 2 adds bounded ports for pairing (`/api/pairing*`), Skills Hub REST
  (`/api/skills/hub/*`), profile setup-command/model/describe-auto plus cross-profile sidebar
  slices, portal/cloud agents snapshots (injectable client), local learning graph + node
  mutations, host SSH/system status, saved gateway connections + OAuth PKCE native sign-in +
  probe/callback (SSH reach reports not_supported), messaging platform catalog/update/test +
  WhatsApp/Telegram onboarding seams + relay-link control seam, browser file-upload staging,
  audio/voice config + TTS/STT + voice list/live session/leases, backup ZIP create/download/
  chunk + transfer chunk/restore seam + legacy checkpoint prune, and Web Access pane routes
  with the injectable gateway restart launcher — see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE2_PARITY.md` for route semantics, tests and
  bounded gaps. Slice 3 adds gateway start/stop/restart + atomic drain-marker controls,
  `/api/health/idle` + `/api/health/retirement` (gateway-owned refusal default plus fence
  seam), `/api/ops/import` + `/api/ops/import-upload` with an injectable import seam,
  `/api/fs/download` + `/api/media` bounded host-local reads, profile open-terminal seam and
  transcript PR scanning, dashboard plugin auto-update/provider persistence, and the
  computer-use permission grant seam — see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE3_PARITY.md`. Slice 4 adds bounded git `gh`
  auth/ship-info/PR routes, managed-root `/api/files/*` + tickets + `/api/media/proxy`, and
  agent-plugin install/enable/disable/update/delete/activate mutations — see
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE4_PARITY.md`. Depth slice 2 adds local-models
  admin (`/api/local-models/*`), gateway multiplexer/backend-migration routes
  (`/api/gateway/migrate*`), Hermes self-update (`/api/hermes/update*`), Webapp window/launch/
  socket-ticket handoffs, `/api/host-terminal`, `/api/display/ws` RFB bridge and streaming
  audio WebSockets (`/api/audio/{speak,transcribe}-stream`) — see
  `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md` for route semantics, tests and bounded
  gaps. Still unported: real SSH tunnels, cross-process token refresh single-flight, plugin-platform remote
  discovery/install, the CLI import/terminal launch pipelines, and host-terminal persistent-shell
  retention; the slice 7 relay proxy buffers HTTP bodies and keeps the remaining Webapp relay
  limits documented in `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE7_PARITY.md`. Ops/diagnostics/logs/analytics/git are
  ported to bounded slices; MCP OAuth start/status/cancel/callback routes are
  ported to the bounded slice above. Cron UI/blueprints, ops/diagnostics/logs/
  analytics, git reads/mutations and bounded profile session fan-out/project
  previews are ported as described above and in
  `docs/parity/DASHBOARD_ROUTES_DEPTH_PARITY.md`; slice 5 adds durable live claim
  cancellation and output-doc/cron-session run-history reconciliation. Remote
  scheduler-provider reconcile and plugin-contributed blueprints remain gaps. Profile
  create/clone/list/active/delete are the bounded administration subset.
  Memory-provider status/selection/config/reset routes are ported
  (`GET /api/memory`, `PUT /api/memory/provider`, `POST /api/memory/reset`,
  `GET/PUT /api/memory/providers/{name}/config`), and
  `POST /api/memory/providers/{name}/setup` persists optional legacy values for a
  registered provider and runs declared external dependency check/install/verify
  steps through an injectable runner (default bounded subprocess runner; pip deps
  report `not_run`), plus provider OAuth status/start seams
  (`/oauth/status`, `/oauth/start`; all memory routes accept `?profile=` sibling scope in
  slice 5), `storage=provider` reads/writes via the
  dashboard provider registry (fail-closed 503/501/400 without saving secrets first),
  legacy `get_config_schema()` panels, dynamic `memory.provider` options in
  `/api/config/schema`, and profile create/rename provider lifecycle hooks with the
  profile secret scope bound. Provider code loading, Python dependency preparation
  and OAuth flow execution remain gaps (the generic curated provider OAuth routes
  are ported; see `docs/parity/MEMORY_PROVIDERS_PARITY.md`).
  `/api/cron/fire` is allowlisted as public on the
  dashboard surface; the gateway API server owns the real NAS-JWT-authenticated
  handler (see `API_SERVER_PARITY.md`), and dashboard cron UI/forwarders are
  ported to the bounded slice above.
- **UI scope**: the embedded client is intentionally lightweight vanilla
  JS/CSS rather than a port of the React `web/` SPA; it does not implement
  theming, i18n, plugin tabs, keyboard shortcuts, attachments/uploads,
  session search, full config editing or the `/api/events` sidebar feed. Chat
  now has approval/clarify cards, tool chips, run status/stop control and
  model-lock/reasoning/service-tier controls.

## Remaining upstream router audit (`403e2102` vs `5b80529`)

Of 399 upstream route rows in `PORT_SPEC/inventory/gateway_routes.tsv` (including the 11
dashboard-auth and 2 memory-OAuth routes added by hand because the generator misses those
modules), 172 are ported as bounded slices and 227 remain `none`. Largest remaining upstream
router groups: `files.py`/uploads (22), `local_models.py` (18), `ops.py` (credentials pool,
pairing, hooks, backup/import routes; 17), `dashboard_ui.py` (font/theme/agent-plugin
mutations/assets; 16), `status.py` (curator, learning, portal/cloud, host/system; 14),
`cron.py` UI routes (13), `messaging.py` + `messaging_relay.py` (17), `git.py` mutations/gh/
PR (12), `audio.py` (10), `skills.py` hub REST (9), `mcp.py` non-OAuth server CRUD/catalog
(8), `profiles.py` session tree/fan-out/describe-auto/setup command (8),
`gateway_connections*.py` (14), `actions.py`/`backend_migration.py`/`transfer.py` (14),
`tools.py` per-toolset config/models/env/post-setup (7), `webapp*.py` (10),
`delegation.py`/`desktop_plugins.py`/`shared_metrics.py`/`ui_preferences.py`/`display.py`
(14), plus `analytics.py` raw-config, `web_server_dashboard.py` SPA fallback and
`api_server.py` platform-event ingestion (5). See `PORT_SPEC/inventory.md` for the ordered
release gap list.

Post-audit depth slices ported additional rows without regenerating the inventory snapshot
above (no `PORT_SPEC` edits here): the themes/plugins/cron/git/profile-scope slice in
`docs/parity/DASHBOARD_ROUTES_DEPTH_PARITY.md` and the 43-route admin slice (UI preferences,
shared metrics, delegation, desktop plugins, `/api/fs/*` + clipboard image, MCP server/catalog,
toolset config/provider/env/models/post-setup, credential pool, hooks, curator, host identity)
in `docs/parity/DASHBOARD_ADMIN_ROUTERS_PARITY.md`, the runtime depth slice (local models,
gateway/backend migration, Hermes update, Webapp window/socket/host-terminal/display sockets,
streaming audio WebSockets) in `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md`, and the
remaining-routers slice 5 (static web assets + theme bootstrap + SPA/API fallback, cron live
cancellation + output-doc/session run reconciliation, memory/model/custom-endpoint profile
scoping, built-in media model catalogs, profile describe-auto seam + export extra files) in
`docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE5_PARITY.md`, and slice 6 (session-bound fs
paths, read-data-url ETag 304, fs download ranges, credential-store/link-chain/namespace
write guards, media-proxy `*.fal.run`, cron trigger force/live-claim 409 + ledger/doc/session
run reconciliation, profile SOUL BOM stripping) in
`docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE6_PARITY.md`. Slice 7 closes the remaining
unregistered router surface: `/api/relay/{connection_id}/{*path}` HTTP forwarding and relayed
WebSocket proxy over saved gateway connections (OAuth refresh/forced 401 retry, response
hardening, redirect containment, injectable HTTP/WS transport seam, relay-ticket admission,
connection removal/re-point socket teardown), plus messaging platform runtime-state/auth-posture
depth — see `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE7_PARITY.md`. Remaining unregistered
upstream route: the dynamic Python plugin backend proxy `/api/plugins/{name}/{path}` (requires
the plugin runtime); see the slice 7 doc for bounded relay/messaging gaps.
