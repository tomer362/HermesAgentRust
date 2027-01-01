# Dashboard remaining web routers — slice 7 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{webapp_relay_proxy,gateway_connections,gateway_connections_reach,
messaging,messaging_relay,webapp,webapp_access,status,dashboard_ui,git,skills,local_models,
actions,backend_migration,transfer}.py`, `hermes_cli/webapp_relay_target.py`,
`hermes_cli/gateway_connections_reach.py`, `hermes_cli/gateway_connections_oauth.py`,
`hermes_cli/gateway_connections_probe.py`, `hermes_cli/web_session_sockets.py` and
`hermes_cli/web_server_surface.py`.

The stale `PORT_SPEC/inventory/gateway_routes.tsv` snapshot still listed many of these routers as
`none`. Checking the registered Axum routes and the upstream `serve_handler_ledger.json` handler
list shows that slices 2–6 had already registered every upstream dashboard HTTP/WS route except:

- `webapp_relay_proxy.py`: `GET/POST/PUT/PATCH/DELETE/OPTIONS/HEAD /api/relay/{connection_id}/{path:path}`
  and the matching WebSocket `WS /api/relay/{connection_id}/{path:path}` — **newly ported here**;
- the dynamic per-plugin backend proxy `/api/plugins/{name}/{path:path}` mounted by
  `web_server_dashboard.py` when a Python plugin declares an `api` file — left as a documented gap
  because this build does not load Python plugin routers.

Everything else in the upstream dashboard routers, dashboard-auth routes, gateway-connections
OAuth/SSH/probe routes, messaging/relay routes, actions/backend-migration/transfer routes, status,
dashboard UI, git, skills hub, local models, webapp/access routes and SPA fallback is already
registered by earlier slices. Slice 7 therefore adds the missing `/api/relay/*` surface and closes
bounded semantic gaps in the two largest adjacent groups (gateway connections reach/teardown and
messaging platform status/test depth).

Every route sits behind the existing dashboard auth/host gate (the relay WebSocket upgrade uses
the existing ticket gate and is reached only through that gate's WebSocket bypass, never through
the normal HTTP bypass). Tests are deterministic tempdir/loopback/fake-transport tests in
`crates/gateway/src/api_server/dashboard/slice7_tests.rs`; no real network or sleeps.

## Implemented

### Webapp relay proxy (`webapp_relay_admin.rs`)

- **HTTP relay**: `GET`/`HEAD`/`POST`/`PUT`/`PATCH`/`DELETE`/`OPTIONS
  /api/relay/{connection_id}/{*path}` (plus `/api/relay/{connection_id}`) only serves on the
  `webapp` surface (`surface_policy.gateway_connections`), requires the normal dashboard auth gate,
  refuses non-`same-origin` `Sec-Fetch-Site` requests (403) and requests without `Sec-Fetch-Site`
  (native/curl) pass as upstream. Unknown/local connections answer 404 `No such connection`; SSH
  connections answer `409 relay_reconnect` with the bounded not-supported detail.
- **Target resolution**: one store snapshot per request resolves token-mode remotes/cloud entries
  (`X-Hermes-Session-Token` plus saved extra headers), OAuth-mode entries (`Authorization: Bearer`
  from the URL-bound token store with near-expiry refresh through `/auth/native/refresh` and one
  forced refresh on a body-less 401 retry; 401/rotation failures map to `relay_reconnect`), and
  refuses entries without a saved credential. OAuth rotation persists through the existing
  `gateway-connection-tokens.json` 0600 atomic store; a 401 on a request with a body is not
  replayed.
- **Request/response shaping**: hop-by-hop headers, `Host`, `Cookie`, `Authorization`, `Origin`,
  `Referer`, `X-Real-IP`, `X-Forwarded-*`, session/gateway/window tickets and dashboard credentials
  never cross; saved connection headers override forwarded browser headers. Responses keep only
  body-describing headers (`content-type`, `content-length`, `content-encoding`,
  `content-language`, `content-disposition`, `content-range`, `accept-ranges`, `vary`,
  `retry-after`, rewritten `Location`) and always add `Content-Security-Policy: sandbox`,
  `X-Content-Type-Options: nosniff`, `Cache-Control: no-store` (cookies/CORS/HSTS/ETag/expires/
  service-worker headers are stripped). Gateway redirects stay under
  `{x-forwarded-prefix}/api/relay/{connection_id}` after browser-style dot-segment resolution;
  off-gateway, whitespace/control/backslash/malformed `Location` values answer
  `502 relay_redirect`.
- **WebSocket relay**: `/api/relay/{connection_id}/{*path}` upgrades only with an `Origin` matching
  the listener host and a single-use `relay` ticket minted by the existing
  `POST /api/webapp/socket-ticket?socket=relay` endpoint. Invalid/missing/forged/wrong-socket
  tickets and host/origin mismatches are rejected before upgrade (`401`/handshake failure) rather
  than Starlette's post-accept 4401 close. Dial targets drop the browser's `relay_ticket`, `ticket`
  and `token` query parameters, append the saved credential (`?token=` for token mode, or a remote
  one-use `/api/auth/ws-ticket` ticket for OAuth mode, with a remote `/api/webapp/socket-ticket`
  `host-terminal` ticket on that path), carry saved extra headers plus the remote `Origin` (never
  the browser's credentials), forward the offered subprotocols and select the remote's chosen
  subprotocol. Text/binary frames flow both ways; close codes propagate with `1005/1006/1015`/
  invalid mapped to `1011`; socket removal/re-point closes live relayed sockets with `4404
  "Gateway removed"` and logout/session revocation closes with `4401 "Signed out"`.
- **Injectable seam**: `WebappRelayTransport` (`send_http` + `dial_ws`) is held on `DashboardState`
  (`set_webapp_relay_transport` under tests). The default implementation uses bounded async
  `reqwest` (no redirects/proxies/cookies, 32 MiB request cap, 64 MiB buffered response cap) and
  `tokio-tungstenite` (15 s dial timeout, 384 MiB frame/message cap). Bodies are buffered rather
  than streamed (documented gap).

### Gateway connections teardown / reach depth (`gateway_connections_admin.rs`)

- `POST /api/gateway-connections` and `DELETE /api/gateway-connections/{id}` now close live relayed
  sockets when an edit moves the dial target or a connection is removed (renames keep sockets
  open); removal also cancels pending OAuth sign-in flights, matching upstream `forget`'s
  sign-in cancellation (token drop already existed).
- Exposed bounded store helpers for the relay reach path (`relay_snapshot`,
  `relay_entry_identity`, OAuth token parse/write/drop) over the existing atomic 0600 registry and
  token store; no public route response exposes tokens or headers.

### Messaging platform depth (`messaging_admin.rs`)

- `GET /api/messaging/platforms` now reads the profile's `gateway_state.json` with real process
  liveness (`pid_exists` + stopped/startup_failed/desired_state checks), projects per-platform
  runtime `state`/`error_code`/`error_message`/`updated_at`/`ingress_url`, returns `pending_restart`
  for a live gateway with no platform verdict, suppresses stale per-platform failures once the
  writer is gone (`gateway_stopped`, or `startup_failed` with the retained exit reason unless
  `desired_state: stopped` maps it back to `gateway_stopped`), reads `home_channel`, and adds the
  WhatsApp `whatsapp_setup` view (`mode`, `allowed_users_set`, `home_channel_set`). Test profiles
  use only their own `.env`/config/state file.
- `POST /api/messaging/platforms/{platform_id}/test` now returns upstream's `auth_posture`
  (`open` / `allowlist` / `pairing` / `deny_all`) for connected platforms with per-user
  authorization surfaces: platform + gateway allow-all flags, platform/gateway/Telegram group
  allowlists, `dm_policy: allowlist`, approved/pending `PairingStore` grants (profile-scoped), and
  the explanatory message counts/warnings. Trusted-inbound and token-free platforms without a
  per-user surface keep the plain `"<Name> is connected."` response. A connected platform's
  runtime `error_message` is surfaced when present (upstream order).
- Messaging relay control remains the existing injectable `RelayControl` seam (default
  `503 gateway_not_answering`); no gateway control socket is embedded in Rust (documented gap).

## Tests

`crates/gateway/src/api_server/dashboard/slice7_tests.rs`:

- Relay HTTP: auth gate on `/api/relay`, local/unknown/SSH/non-webapp refusals, `Sec-Fetch-Site`
  refusal before upstream transport, path validation (`//`, nested `/api/relay/`), saved token +
  custom header forwarding with browser header stripping, response hardening header allowlist,
  upstream 401 -> `relay_reconnect`, transport failure -> `relay_unreachable`, redirect rewrite
  (absolute gateway URL, dot/percent-dot segments, `X-Forwarded-Prefix`) and hidden/off-site
  refusal, OAuth unsigned refusal, near-expiry refresh with token persistence, forced 401 refresh
  on body-less GET and no replay/refresh with a body.
- Relay WebSocket: missing/forged/wrong-socket/no-Origin/wrong-Origin refusal before dialing,
  failed dial refusal, relay-ticket admission, query credential stripping + saved token query,
  subprotocol forwarding/selection, text/binary frame forwarding, remote close code/reason
  propagation, removal and re-point closing live sockets with 4404, OAuth remote socket-ticket
  minting and dial URL.
- Messaging depth: live runtime platform state/updated_at/home_channel/WhatsApp setup, test
  posture deny_all/allowlist/open/gateway-open/pairing/pending/dm_policy, `pending_restart`,
  stopped-gateway stale-error suppression, operator-stopped vs retained `startup_failed`, and
  worker-profile posture isolation from root allowlists.
- Existing slice 2 gateway-connections/messaging tests and the wider gateway suite remain green.

## Gaps / bounded behavior

- Relay HTTP bodies and responses are buffered under 32 MiB/64 MiB caps instead of streamed;
  multi-value response headers are folded through `HeaderValue` per entry and there is no
  request-time upstream read deadline beyond the 120 s client timeout.
- Relay WebSocket pre-upgrade failures answer HTTP errors/handshake refusal instead of accepting
  then closing with Starlette's 4401/4403 codes; the default transport does not implement the
  browser-credential generation rotation model (`web_session_sockets.close_all`) beyond the
  existing dashboard session/ticket revocation and per-connection socket registry. There is no
  background watcher for another writer (native Desktop) editing `gateway-connections.json`;
  in-process save/remove routes close sockets, and an external re-point/removal is picked up on
  the next request rather than proactively.
- Gateway connections SSH tunnels/remote-serve remain unsupported (SMTP-style bounded
  `not_supported` refusal); the HTTP probe route still uses its existing blocking loopback test
  path rather than the new relay transport seam, and OAuth refresh rotation is single-process
  without cross-process single-flight. `/api/plugins/{name}/{path}` backend plugin routers and
  messaging catalog/WhatsApp bridge/Python plugin platform discovery remain unported.
- Messaging platform version 1 gateway liveness uses PID existence plus state-file state
  rather than upstream's command-line/home identity probe, and platform plugin catalog
  installation/hot reconcile (`reconcile-platforms` control socket) remains absent; auth posture
  covers the pinned bundled/plugin authorization env table (no user-plugin custom authz fields),
  and profile-scoped env reads use the profile `.env` rather than external secret-manager source
  keys.
