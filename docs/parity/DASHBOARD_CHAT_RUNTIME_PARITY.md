# Dashboard chat runtime depth

Upstream source: pinned `403e21026342e4fb5856fee10926213e10b9e678`
`gateway/platforms/api_server.py` (`_prepare_session_chat`, `_handle_session_chat*`,
`_handle_session_model_lock`, `_turn_transcript_messages`),
`gateway/platforms/api_server_runs.py` / `api_server_authority_runs.py` (approval /
clarify answer contracts), `hermes_cli/web_routers/sessions.py`, and the sessions
chat client in `web/`.

This extension keeps the existing gateway routes, API-key auth, room grants, dashboard
cookie/token CSRF gate and `/v1/runs` semantics intact. Dashboard `/api/sessions/{id}/chat`
and `/chat/stream` now use the same session-chat runtime as the API-key routes instead of
maintaining a second, shallower SSE stack.

## Implemented

- **Single chat runtime**: dashboard compat routes dispatch to the shared
  `api_server::sessions` buffered/streaming session chat implementation after the
  dashboard host/auth/CSRF gate. A turn still requires an existing session row, acquires
  the SQLite turn lease, respects the shared concurrent-work cap and records
  `source=api_server` turn identity.
- **Request options and route selection**: session chat and `/api/sessions/{id}/model`
  accept `model`/`model_id`, `provider`/`provider_id`, `provider::model` prefixes,
  `route` aliases (configured under `platforms.api_server.model_routes`, plus a bounded
  inline `{model, provider, base_url}` object), and `model_options` (top-level fallbacks
  are also accepted):
  - `reasoning` (`{enabled, effort}`), legacy `reasoning_effort`, `service_tier`, and
    `fast` (`true` -> `"priority"`). Unknown reasoning levels are ignored like upstream;
    `enabled:false`/`none` disables reasoning. Reasoning overrides the profile's
    configured effort for that turn and service tier is applied to
    `chat_completions` and `codex_responses` provider requests.
  - Runtime metadata reports effective `provider`, `model`, `route_source`,
    `requested`, `model_lock`, plus requested `reasoning` and `service_tier` fields.
  - Confirmed session model locks (`browser_model_lock`) persist through
    `POST /api/sessions/{id}/model` or `require_model_lock:true`, are reused when a later
    turn omits explicit route fields, and reject missing-model locks
    (`missing_model`) or non-routable global fallbacks (`model_lock_unavailable`).
    Top-level `reasoning_effort`/`reasoning`/`service_tier`/`fast` fallbacks on the lock
    route are normalized into the persisted lock `model_options` so later turns retain
    the same reasoning and service-tier overrides.
- **Approval and clarify SSE cards**: streamed turns emit upstream-shaped
  `approval.request` / `clarify.request` events carrying `run_id`, `request_id`,
  choices/question metadata and the shared listener run scope. The embedded UI renders
  approval choice buttons and clarify choice/free-text cards and resolves them through
  the canonical `POST /v1/runs/{run_id}/approval` and `POST /v1/runs/{run_id}/clarify`
  endpoints. Those run-control endpoints (including status/events/stop/steer) now accept
  dashboard bearer/session-token/cookie credentials in addition to the API key and room
  grants; dashboard credentials still pass the dashboard host/auth/CSRF gate, and API
  key/room failure shapes are unchanged.
- **Durable run status/events/transcript**: session-stream runs register in the durable
  run store, persist sequenced events as they are emitted (including
  `approval.request`, `approval.responded`, tool events, `assistant.completed` and the
  terminal `run.{status}`), and flush before sending `done`. `run.completed` /
  `run.cancelled` / `run.failed` payloads carry the per-turn assistant/tool transcript in
  `messages`; the durable status record also carries `messages`, `output`, `usage` and
  runtime metadata so `GET /v1/runs/{run_id}` and `GET /v1/runs/{run_id}/events` recover
  the transcript after completion or restart.
- **Idempotency**: dashboard buffered chat uses the shared bounded in-memory
  `Idempotency-Key` cache (same fingerprint/replay semantics as API-key session chat).
  Streamed session chat also caches completed SSE frames for an exact
  `Idempotency-Key` + request fingerprint and replays them with
  `Idempotency-Replayed: true` without another model call.
- **Embedded UI**: chat controls add route/provider/model inputs, reasoning and service
  tier selects, session model-lock checkbox + apply button, run status text and a stop
  control; SSE handling renders approval/clarify cards, tool progress chips (including
  failed tools), stream status, cancellation and transcript updates.
- **Clarify tool opt-in**: dashboard streamed turns expose the `clarify` tool by default
  (the API-key route keeps its existing explicit `platform_toolsets.api_server` opt-in).

## Tests

- `crates/gateway/src/api_server/dashboard/chat_runtime_tests.rs`:
  - buffered dashboard chat exercising route alias, provider/model/reasoning/service-tier
    overrides, persisted lock reuse (including top-level reasoning/service-tier/fast
    fallbacks normalized into the lock), model-lock endpoint validation and idempotent replay;
  - loopback SSE approval card + `POST /v1/runs/{id}/approval` dashboard auth / CSRF
    refusal, durable status/events/transcript after completion and restart, and stream
    idempotency replay;
  - loopback SSE clarify card + clarify answer endpoint, durable clarify/run events and
    embedded UI card/control asset assertions.
- Existing gateway lib tests and `crates/cli/tests/gateway_dashboard.rs` cover the
  preserved auth, CSRF, session mutation and streaming contracts.

## Remaining boundaries

- Stream idempotency caches only completed turns in process memory (not durable across a
  gateway restart) and does not single-flight concurrent identical in-flight streams;
  buffered chat retains the existing bounded cache/single-flight behavior.
- Service tier is emitted only by the direct `chat_completions` and `codex_responses`
  provider transports; Messages/Bedrock/Gemini clients ignore the override.
- Reasoning `enabled:true` without an effort maps to the wire default (`medium`) rather
  than carrying an unset provider-default flag.
- Dashboard chat still uses the SSE route (`/api/sessions/{id}/chat/stream`) rather than
  the WebSocket `/api/ws` RPC lane; live-owner Bot Chat handoff and the transient
  failure re-run lane remain unported. The embedded UI remains a lightweight vanilla
  client (no theming/i18n/uploads/plugins).
