# Dashboard PTY / console / WebSocket relay parity notes

Upstream reference: pinned `403e21026342e4fb5856fee10926213e10b9e678`
(`hermes_cli/pty_session.py`, `hermes_cli/web_routers/chat_ws.py`,
`hermes_cli/web_routers/chat_workspaces.py`, `hermes_cli/console_engine.py`,
`hermes_cli/dashboard_auth/ws_tickets.py`, `hermes_cli/web_session_sockets.py`,
`tui_gateway/event_publisher.py`, `ui-tui/src/{gatewayClient.ts,app/useSessionLifecycle.ts}`).
This extension lives in `crates/gateway/src/api_server/dashboard/{pty,console,workspaces,scope,ws}.rs`
with the TUI bridge in `crates/tui/src/{marker,sidecar}.rs` and `app.rs`/`main.rs`.

## Implemented (bounded)

- **Keep-alive PTY registry** (`dashboard/pty.rs`): 16 sessions max, 30 min
  detached TTL reaped by the dashboard background ticker plus lazily on
  attach/eviction/shutdown, 1 MiB ring buffer, 128 KiB replay chunks,
  per-session drain task, process-group kill on close, supersede close 4409,
  stalled viewer close 1001, child EOF close 4410
  (`Process exited` when the child exits on its own), stalled input close 1013
  with no false stall when a takeover superseded the old viewer. Input writes
  are serialized under an async write lock and run off the runtime with a 5 s
  timeout; a superseded write never marks the replacement's session dead.
  `?attach=` keys include `profile`/`resume` segments so a profile switch
  closes the previous profile's detached PTY; `close_orphaned_sessions`
  releases detached PTYs stranded under a rotated attach token for the same
  `(profile, resume)` or hosting the detached session lease's holder pid
  (parsed from `<profile>/runtime/active_sessions.json`, with `/proc`/`ps`
  ancestor matching); reattach replay timeouts halve the replay limit down to
  16 KiB. Legacy connections (no `?attach=`) keep the 1:1 socket pump and kill
  the child on disconnect.
- **Active-session marker** (`?channel=`): per-channel marker file under the
  OS temp directory (`HERMES_TUI_ACTIVE_SESSION_FILE`), reused across
  reconnects, bounded channel map cleanup on PTY close/reap/shutdown; `fresh=1`
  clears stale contents while keeping the mapping; missing explicit `resume`
  falls back to the marker's `session_id`, sends the implicit
  `{"type":"resume","id":...}` control frame, and cleans markers allocated for
  a different channel that attached to an existing PTY.
- **Workspace picker + size/input takeover**: `GET /api/chat/workspaces`
  returns profile-scoped projects/folders and cached discovered repos merged
  with session-derived git roots (including linked-worktree common roots),
  `scan=1` bounded disk scanning into the `projects.db` discovery cache, and
  `default_cwd`, `home`, `scan_enabled`; `?cwd=` validates existing directories
  (`~`/relative expansion, 400 on dead paths) and reaches a fresh PTY child as
  both its working directory and `HERMES_CWD`/`HERMES_TUI_CWD`. `?cols=`/
  `?rows=` set initial dimensions and update the `hermes-exec` PTY size query
  responder through `PtyControl::resize`. Keep-alive input handling consumes
  resize escapes and JSON resize/input/cancel controls; replacement viewer
  takes over by 4409 while old viewer's resize/input are ignored.
- **Console curated engine** (`dashboard/console.rs` over the injectable
  `TerminalRunner` seam): built-ins `help`, `history`, `clear`, `exit`/`quit`;
  read commands `status`, `version`, `doctor`, `profile`, `config show`/`path`,
  `sessions list`/`stats`, `cron list`/`status`, `logs`; confirmation-gated
  mutating commands `config set`, `sessions rename`, `sessions optimize`,
  `sessions repair` (`--check-only`/`--no-backup`), `cron pause`/`resume`/`run`;
  upstream blocked command list/pairs;
  `?profile=` scope (served or existing sibling profile directory), ready
  profile label, redacted `config show`, output cap/truncation message,
  upstream `clear`/`exit` frames, confirmation matching/error copy, and 60 s
  command timeout/cancel for shell fallback lines. Unknown non-Hermes lines run
  through the local shell runner (preserving previous dashboard console
  behavior); lines beginning with `hermes` or blocked commands fail closed.
- **WebSocket auth scoping + logout revocation**: tickets can bind to one
  socket (`gateway`/`ws`, `pty`, `console`, `pub`, `events`) and the served
  profile; named socket tickets open only that route; profile-bound tickets
  reject other `?profile=` values; subprotocol transport
  `hermes-gateway-ticket.<ticket>` is single-use and selects only the public
  `hermes-gateway` protocol; process-lifetime `?internal=` credential opens
  `/api/ws` and `/api/pub` (not `/api/pty`, `/api/console`, `/api/events`).
  Cookie-authenticated sockets and tickets minted under a cookie session are
  revoked on logout: live sockets close with 4401 (`Signed out`) and tickets
  fail validation; the dashboard ticker also reaps sockets whose cookie session
  reaches expiry (4401). A cookie session's bearer form and RFC 8252 native
  loopback PKCE token/refresh routes share the same in-memory session store.
  `/api/ws`, `/api/pub`, `/api/events` accept only the served profile for
  `?profile=` (403 `profile_scope_mismatch`).
- **PTY emit publication**: PTY children receive `HERMES_TUI_SIDECAR_URL`
  (`/api/pub?channel=...&token|internal=...`) and `HERMES_TUI_GATEWAY_URL`;
  `/api/pub` accepts the internal credential and fans raw text frames out to
  `/api/events` subscribers; the Rust TUI (`crates/tui`) mirrors gateway event
  frames to the sidecar URL as JSON-RPC event envelopes and writes
  `HERMES_TUI_ACTIVE_SESSION_FILE` on session changes; `HERMES_TUI_RESUME` and
  `HERMES_TUI_CWD`/`HERMES_CWD` seed the initial session/cwd.
- **Cross-gateway event relay seam** (`dashboard/event_relay.rs`): `/api/pub`
  broadcasts locally and then calls the injectable `EventRelay::publish`;
  `deliver_relayed_event` fans an incoming peer frame out locally without
  re-forwarding (loop fence). No network transport is wired by default.
- **Close/replay handling**: `/api/ws` closes cleanly on logout with 4401 and
  bounded waits for the RPC server/writer tasks; cookie sessions reaching expiry
  are reaped by the dashboard ticker closing sockets 4401; `close_on_disconnect`
  sessions are reaped in RPC `close_peer` once their last subscriber leaves;
  `/api/events` cleans its channel subscription in a `finally` style path; PTY
  close codes and ring replay above cover the bounded chat reattach contract.

- **ACP WebSocket relay (`/api/acp`)**: feature-gated into the same dashboard auth/security
  path (`is_ws_path`), ticket `socket=acp` scoping, 16-connection cap, served profile only, and
  a dashboard-gated `GET /api/acp/sessions` relay snapshot (bounded `limit`/`offset` paging with
  `total`/`has_more` and `invalid_query` 400s; per-session `pending_permissions` quorum cards).
  `GET /api/acp/sessions/{session_id}` returns one live credential-free row plus `replay_epoch`
  under the same auth gate (404 `acp_session_not_found`). Frames bridge through `hermes-acp`'s
  stdio server core with multi-viewer broadcast/replay/end semantics, permission quorum
  settlement across viewers, slash-command routing and model/service-tier config inventory; see
  `docs/parity/ACP_SERVER_PARITY.md`.

## Tests

- Unit (cross-platform, fake terminal runner): `pty.rs` ring/replay/takeover/
  stalled viewer/stalled input/dead-session reattach/marker files/registry
  capacity/profile-switch close, `console.rs` built-ins/confirmation/config/
  sessions/logs/output cap/shell fallback/blocked commands, `workspaces.rs`
  cwd validation/project+cached repo payload/missing store, `crates/tui`
  marker and sidecar loopback tests.
- Loopback WS/HTTP (gateway): `/api/acp` ticket scoping both ways, handshake, invalid/valid
  editor MCP, relay snapshot viewers/detach and auth gate; workspace picker HTTP + profile scope; PTY
  keep-alive replay, implicit marker resume, force redraw, resize initial
  dimensions, sidecar emit publication to `/api/events`, takeover close 4409,
  marker cleanup, fresh behavior, sibling profile `HERMES_HOME`, bad
  profile/cwd rejection; console curated commands/confirmations/clear/exit/
  profile; ticket socket/profile scoping, subprotocol ticket, logout socket
  close 4401 + pre-logout ticket invalidation, internal credential route
  scoping.

## Remaining gaps

- `/api/pty` still defaults to a local shell/`?command=` rather than spawning
  the Node `hermes --tui`; marker files live in the OS temp directory.
- Background PTY reaping and the detached-lease holder-pid orphan scan are
  ported with `/proc`/`ps` ancestry (no Windows FFI walk); replay halving on
  timeout is bounded without upstream's full slow-link rate calculation or
  host-terminal metadata frame; no `size()` query on the bridge beyond the PTY
  responder dimensions.
- OIDC ports the self-hosted provider config merge, ES*/PS* JWKS verification,
  completed-callback replay cache, native RFC 8252 loopback PKCE token/refresh
  routes, and login-chooser redirect; refresh single-flight/replay cache,
  ES512/P-521, multi-OIDC-provider registry, and Webapp sign-in binding remain
  gaps.
- Console curated command set is a subset (no full argparse CLI families,
  session export/rewind/reset/compress, agent interrupt scope, or REPL);
  `sessions repair` uses SQLite recovery with optional backup/check-only and
  cron pause/resume/run call the shared profile cron store; unknown non-Hermes
  lines execute via the local shell fallback.
- Workspace picker merges cached `discovered_repos`, session-derived git roots
  and bounded `scan=1` discovery over configured roots; non-git session cwds
  stay out of `repos`, matching upstream.
- WebSocket: `/api/acp` is a bounded in-process relay with multi-viewer permission quorum and
  slash/config inventory (no upstream `GatewayACPAgent` RPC projection yet); no
  host-terminal/audio socket routes or Webapp browser-credential generation
  rotation tracking; cross-gateway pub/events relay is an injectable seam with
  no built-in network transport. Logout revocation covers cookie sessions and
  tickets minted under them (plus cookie-expiry reaping and
  `close_on_disconnect` session cleanup), not deployment-token sockets.
