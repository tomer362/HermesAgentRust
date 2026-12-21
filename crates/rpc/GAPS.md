# hermes-rpc parity notes and explicit gaps

Upstream source: `tui_gateway/` at pinned `403e21026342e4fb5856fee10926213e10b9e678`,
primarily `transport.py`, `ws.py`, `rpc_dispatch.py`, `server.py`,
`methods_session.py`, `methods_session_interrupt.py`, `methods_prompt.py`,
`event_replay.py`, `contracts/registry.py`, `contracts/liveness.py`,
`contracts/events.py` and `contracts/sessions.py`.

## Implemented wire/transport core

- JSON-RPC 2.0 envelopes: success/error responses, parse error `-32700`,
  invalid request `-32600`, method not found `-32601` with upstream's
  `unknown method: … — not available on this Hermes backend` text, invalid
  params `-32602`, notifications (no response) and upstream event frames
  (`method: "event"`, `params.type/session_id/payload/seq`).
- Unknown params keys rejected with upstream code `4000` and the
  client/backend version-skew message, using each method's upstream contract
  key set.
- Bounded newline-delimited stdio transport (`serve_stdio`/`run_stdio`) and
  loopback/WebSocket transport (`accept_websocket`/`serve_websocket`) sharing
  one dispatcher. Both emit `gateway.ready` first; WebSocket adds
  `heartbeat: true`. `gateway.ping` is answered inline on the connection loop.
- Per-connection bounded outbound mailbox (`OUTBOUND_CAPACITY = 1024`) and
  `MAX_FRAME_BYTES = 16 MiB`; a slow subscriber is cancelled/unsubscribed so
  another subscriber is not stalled.
- Per-session monotonic event `seq` and bounded replay ring matching upstream
  limits (512 events/session, 64 sessions, 4 MiB/session, 64 MiB process), with
  `session.events.since` and `session.events.stats`.
- Methods: `ping`, `gateway.ping`, `gateway.capabilities`,
  `client.capabilities`, `session.create`, `session.list`, `session.resume`,
  `session.status`, `session.active_list`, `session.interrupt`,
  `session.steer`, `session.close`, `session.delete`, `session.events.since`,
  `session.events.stats`, `prompt.submit`.
- Chat events: `gateway.ready`, `message.start`, `message.delta`,
  `tool.start`, `tool.complete` (runtime TurnEvent only exposes call
  id/name), `message.complete` (text, usage, status, error, recoverable,
  response_previewed) and per-session replay.
- `ProfileBackend` drives the existing `hermes-runtime` turn loop
  (`run_turn_steered`), `hermes-sqlite::SqliteSession`,
  `hermes-providers::ChatModel` (profile route or scripted `FixtureModel`),
  `hermes-tools::Tools` and the profile system prompt/tool pin helpers.

## Behavioral gaps within implemented methods

- The server serves one profile root; `profile` is accepted but not used to
  route to another profile (upstream app-global multi-profile hosting).
- No auth/tickets, WebSocket subprotocol negotiation, `client.capabilities`
  persistence (`client_activity` is always false), or server→client requests
  (`clarify`, `approval`, `sudo`, `request.cancel`). Tools fail closed through
  the runtime's unattended approval decision instead of prompting a client.
- A live session ID equals its stored ID (upstream mints a fresh runtime ID on
  resume); the SQLite session lease is opened per turn rather than held for the
  live session lifetime.
- `session.create` rejects non-empty seed `messages` and `parent_session_id`
  branching; `cols`, `cwd_explicit`, `reasoning_effort`, `fast`,
  `service_tier`, `close_on_disconnect`, `hidden`, `room_plumbing` and
  `follow_profile_config` are accepted and ignored. `idempotency_key` and
  pending title/model/provider/cwd/source are supported.
- `session.list`: store-backed human-facing rows only; `include_hidden` is
  ignored, `started_at` uses the store's last-active timestamp, and compression
  lineage (`_lineage_root_id` is null) / `resolved_id` are not projected.
  `session.most_recent` is not implemented.
- `session.resume`: cold/live snapshots only; `lazy`, `defer_history` and
  `eager_build` are accepted and ignored. `inflight`, `queued`,
  `pending_approval`, `open_requests`, `todo_state` and `auto_continue` are
  absent/null. While a turn runs, the snapshot carries the last completed
  transcript, not live deltas.
- `prompt.submit`: busy sessions answer `4009 session busy` instead of
  upstream's queue/steer/redirect admission. Truncation/rewind fields answer an
  explicit unsupported error. `display_kind`, `surface`, voice fields,
  attachments and images are accepted and ignored. `session.steer` queues into
  `hermes_runtime::SteerQueue`; `session.redirect` is absent.
- `tool.start`/`tool.complete` omit call arguments, result previews, durations
  and todo snapshots because the runtime `TurnEvent` carries only call id/name.
- `session.delete` only deletes SQLite rows (no transcript/media directory
  cleanup or onboarding cleanup); active-session refusal code `4023` and
  missing-row `4007` match upstream. `session.close` matches upstream's
  `{closed: bool, messages: []}` shape but omits plugin finalize messages.
- `session.status` returns a bounded text summary (session/title/model/provider/
  cwd/message count/status/token totals); upstream's full rendered `/status`
  (context, billing, egress, goals, MCP, etc.) is not ported.
- System prompt refresh epochs and full prompt identity/rebuild semantics are
  simplified; stored prompts are reused and first-turn prompts pinned.
- `gateway.ready` advertises an empty skin and `change_events: false`; there is
  no skin watcher, workspace file watcher, usage ticker, background review,
  compression or turn auto-continue.

## Unported upstream methods (answer `-32601`)

Inventory methods not registered by this crate:

`approval.pending`, `approval.received`, `approval.respond`, `billing.state`,
`billing.step_up`, `bot_delivery.list`, `bot_relay.deliver`,
`bot_relay.outbox.drain`, `bot_relay.reply`, `bot_relay.roster.sync`,
`browser.manage`, `clarify.lock`, `cli.exec`, `client.activity`,
`clipboard.paste`, `command.dispatch`, `complete.path`, `complete.slash`,
`config.get`, `config.set`, `connection.respond`, `connectors.accounts`,
`connectors.accounts.remove`, `connectors.accounts.rename`,
`connectors.catalog`, `connectors.connect`, `connectors.list`,
`connectors.operation.status`, `connectors.operation.wake`,
`connectors.policy.get`, `connectors.policy.set`, `connectors.tools`,
`delegation.pause`, `delegation.status`, `diagnostics.share_nous`,
`display.install`, `display.lease.acquire`, `display.lease.release`,
`display.observe`, `display.start`, `display.status`, `display.stop`,
`display.switchSandboxImage`, `display.thumbnail`, `file.attach`,
`free_tier.ack_notice`, `free_tier.challenge_result`, `free_tier.claim_nudge`,
`free_tier.provision`, `free_tier.status`, `groups.capabilities`,
`handoff.fail`, `handoff.state`, `i18n.catalog`, `i18n.languages`,
`image.attach`, `image.attach_bytes`, `image.detach`, `image.generate`,
`image.render`, `input.detect_drop`, `llm.oneshot`, `machine.facts`,
`model.disconnect`, `model.options`, `model.save_key`, `onboarding.set_run`,
`onboarding.skip`, `onboarding.start`, `onboarding.state`, `paste.collapse`,
`pdf.attach`, `pet.cancel`, `plugins.catalog.lookup`, `preview.restart`,
`profiles.create`, `project.facts`, `prompt.background`, `prompt.btw`,
`request.answer`, `session.archive`, `session.branch_stored`,
`session.compress`, `session.control`, `session.control.read`,
`session.foreign.import`, `session.foreign.list`, `session.foreign.preview`,
`session.most_recent`, `session.set_hidden`, `session.title`,
`session.workspace.move`, `setup.runtime_check`, `setup.status`,
`shared_metrics.*`, `shell.exec`, `slash.exec`, `spawn_tree.list`,
`spawn_tree.load`, `spawn_tree.save`, `subagent.interrupt`, `subagent.list`,
`subagent.roster`, `subagent.steer`, `subagent.tail`, `subscription.preview`,
`system.battery`, `vault.add`, `vault.list`, `vault.lock`,
`vault.preview.fill`, `vault.remove`, `vault.source.set`, `vault.sources`,
`vault.unlock`, `verification.status`, `voice.record`, `voice.toggle`,
`voice.tts`, `wake.feed`, `wake.pause`, `wake.resume`, `wake.start`,
`wake.status`, `wake.stop`.
