# Gateway API server parity notes and explicit gaps

Upstream source: `gateway/platforms/api_server.py` and its route modules
(`api_server_*.py`), plus `gateway/cron_fire.py`, `gateway/drain_control.py`,
`plugins/cron_providers/chronos/verify.py`, `gateway/readiness.py`, at pinned
`403e21026342e4fb5856fee10926213e10b9e678`.

This port lives in `crates/gateway/src/api_server/` and keeps the listener,
`/p/<profile>/` prefix, dashboard compatibility dispatch and WebSocket routes
intact. All API-key routes use constant-time bearer checks and fail closed.

## Implemented in this completion slice

- **Missing advertised routes**
  - `GET /health/detailed` (Bearer auth): status/readiness (`state_db`,
    `session_store`, `config`, `model`, `disk`, `gateway`,
    `background_queues`), `platforms.api_server.metrics`, `api_server`,
    `metrics_today`, `last_heartbeat`, `active_agents`, `gateway_busy`,
    `gateway_drainable`, `gateway_state`, `exit_reason`, `updated_at`, `pid`.
    `state_db` runs the real read-only `hermes_sqlite::session_store_health`
    probe on `sessions.sqlite3`; config uses the merged-config parser. Disk
    utilization probing is explicitly marked `disk probe not ported` rather
    than reporting a fabricated percentage. `gateway_state` reports
    `draining` while an active `.drain_request.json` marker is present.
  - `GET /v1/skills` (Bearer auth): `{"object":"list","data":[...]}` with the
    profile-local `name`/`description`/`category` projection, matching
    upstream's `/v1/skills` envelope. Enumeration errors return the upstream
    `500` `server_error` shape.
  - `GET /v1/toolsets` (Bearer auth): `{"object":"list","platform":"api_server",
    "data":[...]}` with implemented registry toolsets, enabled state resolved
    from `platform_toolsets.api_server` (or the default bundle), and concrete
    tool names. Shares the dashboard toolset rows.
  - `GET /api/model/options` (Bearer auth for API-key callers): moved into the
    gateway router with compat dispatch so an `API_SERVER_KEY` bearer gets the
    native API-server handler (default `include_unconfigured=true`, honoring
    `include_unconfigured=false` and `explicit_only` query flags) while
    dashboard-token/cookie callers keep the existing dashboard gate and
    payload. `/p/<profile>/api/model/options` works for the served profile and
    fails closed for foreign profiles.
  - All four paths honor `/p/<profile>/` prefix stripping/rejection and require
    auth (unauthenticated calls return `401 gateway_auth_failed`).

- **Cron fire webhook (`POST /api/cron/fire`)**
  - Verifies real JWT signatures with Ring: `RS256`/`RS384`/`RS512` and now
    `ES256` (P-256) / `ES384` (P-384) using fixed-width JWS signatures.
  - Accepts inline RSA/EC SubjectPublicKeyInfo PEM and a JWKS URL. JWK RSA
    (`n`,`e`) and EC (`crv`, `x`, `y`) components are validated against the
    algorithm, rejecting curve/alg mismatches and symmetric/`none` tokens.
  - Process-wide bounded JWKS cache keyed by URL (300 s TTL, 16 entries),
    matching upstream's cached `PyJWKClient`; an unknown `kid` from a cached
    set triggers one forced refresh (key rotation) without a per-request fetch.
    Fetches keep the no-redirect, 5 s timeout, explicit `Accept`/`User-Agent`
    behavior and fail closed.
  - Still authenticates only with the NAS JWT (never `API_SERVER_KEY`),
    validates `aud`/`exp`/`nbf` leeway/optional `iss`/`purpose == cron_fire`,
    honors ESTOP, honours drain refusal, and deduplicates a redelivered
    `fire_at` slot through the durable cron claims store.

- **Drain gating**
  - Reads `{profile}/.drain_request.json` (and the enclosing launch home's
    marker) with upstream's staleness rules: malformed bodies stay active,
    a different instantiation epoch or `requested_at` older than one hour is
    stale/ignored.
  - New agent work on `/v1/chat/completions`, `/v1/responses`, `/v1/runs`,
    `/api/sessions/{id}/chat`, `/api/sessions/{id}/chat/stream`, and
    `/api/cron/fire` returns `503` with `code: "gateway_draining"` and
    `Retry-After: 1`; `/health` remains unauthenticated/available and
    `/health/detailed` reports the draining state.
  - Bounded API metrics count buffered Chat Completions and session-chat turns
    (requests/messages/tokens/latency p95, UTC day rollover) and expose active
    and stored run counts in `/health/detailed`.

## Remaining parity gaps (not in this slice)

- **Clarify / resolve-unknown session authority**: bounded authority identity is now attached to
  every admitted `/v1/runs` and session-stream run (`admission_id`, per-session
  `execution_generation`); `POST /v1/runs/{id}/clarify` validates a supplied generation against
  the authority (`409 stale_generation`), and `/resolve-unknown` resolves an exact unknown
  admission/generation once, replays the committed receipt idempotently and settles the run as
  `cancelled`/`interrupted`; capabilities advertise `run_unknown_resolution: true` and
  `endpoints.run_resolve_unknown`. Still not ported: full upstream `session_authority` durable
  FIFO/admission ownership, durable pending approval/clarify projections, forced owner epoch
  recovery and authority-integrated steer/stop. Marking a run unknown on owner loss is a
  process seam (`RunRegistry::mark_unknown`) and hydrated statuses already `unknown` are
  preserved. Streamed run approvals share the gateway approval registry and messaging
  authority/transport (see `docs/parity/GATEWAY_APPROVAL_PARITY.md`).
- **Startup gate / live adapters**: the listener binds only after profile state
  and stores are initialized, and this standalone listener has no gateway
  runner/adapters map. There is no cold-boot wait-for-adapters gate, no
  in-process active-work reservation before body parsing, and no shutdown
  drain writer/control-socket `cron-fire` verb. Drain refusal is checked after
  Axum buffers the request body.
- **Platform event ingress**: `POST /api/platforms/{platform}/events` is not
  ported (no per-platform event verifier bridge on this listener).
- **Memory / session continuity**: upstream's in-process
  `ApiServerMemorySessions` manager cache (session-keyed memory-provider
  checkout/checkin, idle/LRU eviction, mid-turn compression rotation) is not
  ported; each turn builds its own runtime (a configured external provider is
  built and initialized per turn, with no cross-turn manager cache). Upstream's
  `api_server` HTTP route table itself has no memory write endpoints; the
  dashboard memory-provider status/selection/config/reset routes are ported in
  `crates/gateway/src/api_server/dashboard/memory.rs` (see
  `docs/parity/MEMORY_PROVIDERS_PARITY.md`).
- **Session chat re-run lane**: the bounded transient-failure re-run
  (`result_retry_action` -> `resume_unanswered_turn`) and live Bot Chat
  mailbox/authority handoff are not ported; session chat streaming approvals reuse the shared
  approval registry, while transient classification remains open. Dashboard/API-key session
  chat share the same runtime (route/model options, lock, durable run events/transcript,
  approval/clarify and idempotency); `/v1/runs/{id}*` also accepts dashboard credentials
  behind the dashboard host/auth/CSRF gate (see `docs/parity/DASHBOARD_CHAT_RUNTIME_PARITY.md`).
- **Response-store extras**: body LRU, conversations, request fingerprints,
  admissions and output ordering are ported; canonical admission settlement
  against legacy `state.db` rows/tombstones on open and the legacy migrated-row
  settling pass are not ported.
- **Metrics/readiness completeness**: streaming turns, `/v1/runs`, and
  `/v1/responses` do not currently increment the lightweight API metrics;
  disk utilization and delegation queue probes are simplified.
- **Other API-server surface still bounded earlier**: CORS middleware,
  plugin-registered handlers, model-route live enrichment, audio/realtime and
  admin config write routes remain out of scope; see `DASHBOARD_PARITY.md` for
  the dashboard/WebSocket surface and its gaps.

## Tests added in this slice

- `api_server::surface_tests::native_health_detailed_skills_toolsets_and_model_options_auth_and_prefix`
  (auth fail-closed, `/p/<profile>/` scoping, `/health/detailed` shape,
  skills/toolsets envelopes, native model options query defaults).
- `api_server::surface_tests::drain_marker_refuses_new_agent_work_but_keeps_health_and_stale_markers_ignored`
  (drain refusal on all agent-start routes, health availability, stale marker
  expiry).
- `api_server::surface_tests::cron_fire_verifies_es256_via_jwks_caches_and_refreshes_rotated_kid`
  (loopback JWKS server, ES256 real signature, cache reuse, rotation refresh).
- Extended `cron_fire_verifies_jwt_dedupes_fire_at_and_honours_estop` for drain
  refusal and `session_chat_model_lock_and_idempotency_replay` for
  `/health/detailed` metrics.
- `api_server::cron_api::tests::{ec_signatures_accept_p256_p384_and_reject_curve_or_alg_mismatch,
  parse_ec_spki_reads_uncompressed_public_points,
  inline_ec_pem_verifies_es256_and_es384_fire_tokens}`.


## Continuity and hosted-room runtime extension (branch `feat/gateway-session-continuity`)

### Implemented
- **Messaging continuity (`crates/gateway/src/{router.rs,routes.rs,continuity.rs,settings.rs}`)**
  - Shared session-key routes now persist source identity, owning gateway pid and pending inbound
    events in `sessions/gateway_routes.json`; `session_metadata` records the same `session_key`,
    `chat_id`, `chat_type`, `thread_id`, `user_id`, platform `source` and profile.
  - `/new` and `/reset` clear queued/pending work and start a new routed session; `/queue`, `/steer`
    and `/stop` are handled. `busy_input_mode: steer` injects text into the running turn through
    `SteerQueue` (delivered by `run_turn_steered`) and falls back to the FIFO queue when the turn
    cannot accept guidance (non-text or no tool boundary).
  - Pending events and active interrupted turns survive shutdown/restart and are re-admitted through
    normal authz on boot (`resume_pending`), preserving the routed session id. The router honours
    the shared `.drain_request.json` marker and refuses new turns while draining.
  - Lifecycle tracker writes `gateway_runtime.json` atomically (owner pid, start time, heartbeat,
    state, active turns, queued/session ownership), drives the idle-exit hook from
    `gateway.unmanaged_idle_exit_seconds` (0 disables), and `/health/detailed` exposes an
    `ownership` object with runtime sessions and durable-run counts.
- **Hosted-room runtime (`crates/sqlite/src/hosted_room_{log,driver,attachments,context}.rs`,
  `crates/rpc/src/{roomlink,groups,groups_discussion}.rs`, `crates/gateway/src/hosted_room.rs`,
  `crates/gateway/src/api_server/rooms.rs`)**
  - Durable room identity and append-only event log with monotonic sequence allocation,
    idempotent event replay, cursor checks, disband tombstones and compare-and-swap authority-epoch
    claims. Authority claims revoke older peer grant reservations and grant verification now checks
    the durable room authority epoch, so stale-epoch grants fail closed.
  - Driver lease acquisition/renewal/release fenced by room authority epoch and monotonic
    process/lease generations; queued task admission/start/settle/cancel plus recovery that marks
    abandoned running attempts `indeterminate` instead of silently re-running them.
  - Room settings (`room.context_set`): purpose/notes validation, routing modes
    (`everyone`/`lead`/`auto`), lead-seated check, omitted-routing preservation and replayable
    updates read back by `groups.state`.
  - Stop/Continue/Retry/Discard actions: `groups.stop` appends the idempotent
    `room.stop_requested` fence and cancels queued/deferred tasks or moves running/indeterminate
    attempts to durable `stopping`; `groups.continue` validates a paused `room.activity` bounded
    discussion (stop/newer-thread fences, max 5 Continues) and appends `room.continued`;
    `groups.retry` requeues an exact deferred attempt; `groups.discard` cancels an exact
    indeterminate attempt and replays idempotently. `groups.state` projects retry/discard
    pending actions, live member activity and peer route statuses.
  - Attachment manifest/task-manifest policy (identifier, basename, MIME/kind, per-file/per-message
    limits), MIME-byte sniffing, private SHA-256 blob store, upload idempotency, commit to event
    with frozen recipients (rollback on failed event append), verified reads and a viewer
    authority-epoch fence. `groups.attachment.upload`/`.download` and `groups.send` attachment
    commitments are exposed over RPC.
  - Shared RoomLink module (`hermes_rpc::roomlink`, also re-exported by `gateway::hosted_room`):
    direct-only link-mode policy, endpoint validation, installation signing secret, canonical
    catalog/execution-policy digests, scoped HMAC grants, reservation/revocation primitives and
    catalog validation. Both `/v1/room-members/*` HTTP grants and RPC `groups.peer.invite|revoke`
    mint/verify the same tokens; grants minted on one surface work on the other.
  - Peer route registration (`groups.peer.register`, bounded): target URL/catalog/grant-scope
    validation, loopback/HTTP probe of the target's `/v1/room-members/capabilities` (5 s timeout,
    no redirects, catalog and scope equality checks), route persistence in
    `shared-state.db` (`hosted_room_peer_routes`) with stable cancellation/trace identity across
    re-registration, status projection in `groups.state`, and route cleanup on disband.
  - `groups.changed` push seam (`crates/rpc/src/server.rs`): room/task mutations broadcast a
    session-less `groups.changed` event naming the moved `room_ids` and a monotonic
    `broadcast_id` derived from the replay epoch; `gateway.ready` advertises `change_events: true`.
  - Discussion planner basics (`crates/rpc/src/groups_discussion.rs`): pure deterministic roster
    validation (2–6 members, unique ids/handles/profiles, reserved `@all`/`@everyone`), mention
    resolution, pending-discussion selection, `(pass)` handling, watermarks from terminal events,
    round/message ceilings, Continue budgets, deterministic `dtask:`/turn coordinates, prompt
    rendering with room context, and auto-routing pending/fallback decisions; pause/fence helpers
    back `groups.continue`.
- **HTTP/RPC grant cross-checks**: `crates/gateway/src/api_server/surface_tests.rs` verifies grants
  minted via RPC `groups.peer.invite` work on HTTP `/v1/room-members/capabilities` and grants
  minted via HTTP invitation can be revoked via RPC `groups.peer.revoke`.

### Tests
- `crates/gateway/src/router/tests.rs`: `/queue`+`/steer` command flow, steer injection with no
  follow-up turn, drain refusal/clearing, pending resume into the same session, runtime/session
  ownership and session metadata identity.
- `crates/gateway/src/{continuity,hosted_room,routes}.rs` and `crates/sqlite/src/hosted_room_*.rs`
  unit tests for drain staleness, ownership tracker, direct/relay link policy, room-log authority
  claims, context validation/routing/replay, driver recovery/epoch fencing, attachment
  policy/read/viewer fences.
- `crates/gateway/src/api_server/surface_tests.rs`: `/health/detailed` ownership projection, room
  grant invite/capabilities/refresh/revoke/dispatch, and HTTP↔RPC grant interoperability.
- `crates/rpc/src/{roomlink,groups_discussion}.rs` unit tests (grant round-trip/catalog digest
  validation, planner roster/mentions/pass/rounds/Continue budget, link policy).
- `crates/rpc/tests/groups.rs`: room log/rename/disband, driver lease/task state machine, context,
  attachment upload/send/download, Continue, Stop, Retry/Discard coordinates and approve
  fail-closed, peer invite/revoke/reservation, fake-peer loopback `groups.peer.register` with route
  identity preservation and scope/protocol refusals, and `groups.changed` loopback stdio push.
- `crates/cli/tests/gateway_continuity.rs`: loopback Telegram+provider tests for `/new`, queue,
  `/steer` fallback, drain gating and restart resume, plus a loopback API-server test for
  hosted-room authority-epoch fencing and relay denial.

### Remaining gaps
- Upstream's full session-authority durable FIFO/approval/clarify stores, heartbeat-watch scheduler,
  delegation auto-resume tick and home-channel shutdown notices are not ported; this slice provides
  the persisted queue/resume hooks, tracker and refusal gate.
- Hosted-room driver/attachment paths are bounded library primitives exercised by tests and grant
  authority checks; the background hosted-room service worker/lease keeper, WebSocket attachment
  routes, task-input materialization into member turns and full policy checkpoint/receipt
  projections remain open.
- Hosted-room depth extension (`crates/rpc/src/{roomlink,groups,groups_discussion}.rs`,
  `crates/sqlite/src/{hosted_room_log,hosted_room_driver,hosted_room_attachments,hosted_room_context,hosted_rooms}.rs`,
  `crates/rpc/tests/groups.rs`): `groups.capabilities|list|create|state|send|rename|context|log|
  disband|stop|continue|retry|approve|discard|attachment.upload|attachment.download|
  peer.invite|peer.revoke|peer.register` and `groups.authority.claim` are served over the
  authenticated TUI JSON-RPC dispatcher (stdio and `/api/ws`), backed by SQLite room listing,
  atomic rename, server-owned `message.user` actor/event-id hashing, payload validation,
  replayable disband and authority claim lookup. `groups.approve` validates exact coordinates but
  fails closed (`room_approval_not_pending`) because this standalone backend has no live room
  approval waiter; task member matching uses the driver's stored target profile until the
  target-member column is added. Still open: full upstream hosted-room Discussions service worker
  and publication plans (planner is a pure module, not a running driver), replication
  (`groups.replicate`/`replica_state`) and promote/demote, peer runs HTTP dispatch/stop/approve
  transport and network route revocation on disband, full `groups.driver` clock injection,
  `groups.send` auto-starting/advancing a driver, and broad event-kind/actor validation parity.


## Approval transport and live waiter binding slice

Shared approval authority/registry, messaging turn cards/buttons and `/approve`/`/deny` reply
resolution are documented in `docs/parity/GATEWAY_APPROVAL_PARITY.md`.
