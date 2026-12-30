# Bot Mode roster, peer/relay DM delivery and messaging tool depth

Bounded extension on branch `feat/bot-mode-peer-messaging` from `dev/port` (`d428ac3`), compared
with upstream `403e21026342e4fb5856fee10926213e10b9e678` (`bots/roster_probe.py`,
`bots/failure_reasons.py`, `bots/relay.py`, `bots/dm_delivery.py`, `bots/dm_coordination.py`,
`bots/dm_outcome.py`, `bots/delivery_status.py`, `bots/live_delivery.py`,
`tools/message_agent_tool.py`, `tools/react_to_message_tool.py`, `gateway` peer/relay handlers and
their tests).

## Implemented

### Bot Mode roster/profile discovery seam (`crates/tools/src/messaging/roster.rs`)
- `BotProfile`/`BotRoster`/`PeerConfig` + injectable `RosterSource` with filesystem default
  `FsRosterSource` (`discover_roster`). Profiles are discovered from the install root's
  `profiles/` directory using the profile-id grammar, live identity markers and `.deleted`
  tombstones (infra/staging dirs are excluded).
- `profile.yaml` parsing for `ui_meta.hermes-bots` (managed flag/title), `display_name` and
  `description` (single-line capped role lines); `@hermes` maps to the default profile only while
  no real `hermes` profile exists.
- Friendly-name/Desktop-slug alias forms, exact-folder-id precedence, ambiguous-alias fail-closed
  resolution, local claim sets and taken forms.
- Install-root `config.yaml` `bot_peers` validation (`url` HTTP(S), `note`, `HERMES_PEER_<NAME>_KEY`).
- Canonical Bot Chat protocol section (roster roles, peer/remote addenda, v3 single-reply contract),
  deterministic per-home cache, legacy SOUL protocol stripping and a capability fingerprint over
  roster/roles/peers/remote roster.

### Failure reasons and relay store (`failure.rs`, `relay.rs`)
- Closed reason vocabulary, ordered provider-error classifier (auth outranks quota), retry-action
  policy (`resume`/`compress_then_resume`/`none`) and vocabulary-guarded delivery failure reasons.
- Desktop-relay file store (`bot_relay/{roster.json,outbox,claimed,replies}`): validated remote
  roster roundtrip, exact-id target resolution (exact handle/profile before title slug),
  ambiguity detection, reply-safe target forms, `@handle@connection` sender-stamp qualification,
  tri-state liveness with `runtime_offline` fail-fast and unknown fail-open, TTL expiry
  (`queued_expired`), oldest-first claims, canonical claimed-envelope replay until reply,
  `delivery_timeout` settlement, pre-upgrade `unknown` settlement, first-wins reply writes,
  reason classification and stale artifact sweeping.
- Injectable `Clock` (shared `hermes_runtime::clock`) for every TTL/replay/sweep decision.

### Peer gateway transport (`peer.rs`)
- `PeerTransport` trait and `HttpPeerTransport` over the peer's stock API server: Bot Chat
  lookup (`GET /api/sessions?title=...&include_hidden=1`), create-if-missing
  (`POST /api/sessions` `{title, source: "bot_peer_dm"}`), synchronous turn (`POST
  /api/sessions/{id}/chat` with optional `author`), `/p/<profile>` multiplex prefixes, ambiguous
  `hermes` profile refusal, no cross-origin redirects, key redaction/missing-key refusal,
  accepted-but-timed-out pending outcome (`Do NOT resend`), queued Bot Chat response and silence
  marker stripping (`NO_REPLY`/`[SILENT]`).
- Peer target parsing/normalization and profile `.env` key resolution (sender profile, then install
  root).

### DM coordination, receipts, status and completion (`dm.rs`, `author.rs`)
- Turn-author identity (`bot:<profile>`, `bot:<origin>/<profile>`), hostname origin override,
  `HERMES_TURN_AUTHOR` parsing/serialization and `a2a:` key.
- `BotModeRuntime` with injectable roster source, peer transport, local delivery transport, clock
  and completion registry.
- Target routing: `<peer>/<agent>`/bare peer (with local/peer collision ambiguity refusal),
  connection-qualified relay (`<handle>@<connection>`) before local look-alikes, local folder/handle/
  friendly-alias resolution, self refusal, one-reply-path refusal when replying to the turn author,
  invalid-target/roster errors with teammate/peer lists.
- Attribution prefix (`Message from 🤖 <display> (@<handle>):`), `Constraints:`/`Reply needed:`
  envelope lines, `[no reply needed]` marker for notify-only (`expects_reply=false`), max message
  length and fan-out max.
- Fan-out target splitting/deduplication by destination (comma-containing friendly names resolve
  whole), one combined completion notice per fan-out once all members settle, single notices for
  single deliveries, and no notice/wake for notify-only sends.
- Delivery receipts in `<profile>/runtime/bot_live_delivery/<id>.json` (atomic, private, BOM-tolerant
  exact-id reads fail closed on malformed tickets; session ownership checks; URL/ID validation),
  `FileLocalDeliveryTransport` ensuring the target's hidden canonical `Bot Chat` session exists,
  queued admission with stable delivery ids and blocked target-state detail.
- Sender-owned cancellation by `delivery_id` (32–64 lowercase hex): only the original author may
  cancel, terminal requests answer already-finished, pending unadmitted requests fail closed,
  queued requests are withdrawn with `cancelled`, running requests report `stopping`; machine/peer/
  relay requests are not cancellable locally.
- Read-only delivery status strip (`list_sender_deliveries`) with pending states
  queued/claimed/working/waiting_on_you and failed visibility (24 h), preview stripping attribution,
  typed failure reasons; `BotModeRuntime::poll_delivery` deterministically refreshes local receipts
  and relay replies, settles outcomes and returns completion notice text (`done` flag).

### Tool schema/action behavior (`crates/tools/src/messaging.rs`)
- `message_agent`: full closed schema (target/message/constraints/expecting/expects_reply/cancel).
  Legacy explicit-allowlist/platform-bridge path is preserved; managed Bot Mode installs require
  the canonical `Bot Chat` session title, use roster/peer/relay/local delivery, return upstream
  shaped acks (`status`, `delivery_id`, `to`, `expects_reply`, `reply_delivery`, `detail`,
  `target_state`, fan-out entries), and fail closed outside Bot Chat or on unmanaged installs.
- `react_to_message`: full schema (emoji, message_row_id, messages_back, plus legacy explicit
  platform/chat_id/message_id). Durable transcript path uses a `MessageReactionStore` seam with
  SQLite production backend (`crates/sqlite/src/message_reactions.rs`: one reaction per row/author,
  replace/retract/duplicate-emoji clear, row ownership checks, latest-user offset stepping, active
  rows only) and deterministic `MemoryReactionStore`; emits `message.reaction` through the desktop
  backend when attached; platform bridge reaction path remains for inbound/current-message
  reactions. Missing session/store/bridge/target all fail closed.

### Gateway, RPC and CLI wiring
- `AgentTurnRunner` enriches the messaging context with profile home, durable session id, session
  title (from SQLite), inbound source coordinates and turn author, and attaches the Bot Mode runtime.
  `gateway_tools` exposes messaging tools on managed installs only in the canonical Bot Chat
  (`api_server` Bot Chat sessions included); explicit `platform_toolsets` opt-in remains.
- `/api/sessions` accepts `source: bot_peer_dm` and creates the canonical Bot Chat hidden; peer
  `POST /api/sessions/{id}/chat[/stream]` carries `author` into the turn's messaging context and
  gives Bot Chat turns the messaging toolset. Chat model/system prompts and other API contracts are
  unchanged.
- JSON-RPC (`crates/rpc/src/server.rs`): `bot_relay.roster.sync`, `bot_relay.outbox.drain`,
  `bot_relay.reply`, `bot_relay.deliver` (validated, explicit `runtime_unavailable` authority
  refusal) and `bot_delivery.list` with upstream method/param/code shapes.
- CLI `hermes peer dm <peer>[/<agent>] [message] [--json]` uses the shared `HttpPeerTransport`
  (stdin message support, `HERMES_TURN_AUTHOR` forwarding, typed failures); `run`/`status`/`stop`
  remain explicit parity errors.

## Tests (deterministic, no sleeps)
- `crates/tools/src/messaging/{author,chain,dm,failure,peer,reactions,relay,roster}.rs` unit tests:
  fake-clock TTL/replay/timeout/sweep, roster discovery/tombstones/hermes handle/aliases/peers,
  relay validation/resolution/ordering/reply immutability, outcome lines/combined summary/completion
  groups, receipt status/listing, failure classifier fixtures, peer parsing/silence, reaction
  semantics.
- `crates/tools/tests/bot_mode_messaging.rs`: fake roster source, recording fake peer/local
  transports and fake clock; Bot Chat gate containment, peer attribution/author/profile/completion,
  peer/local collision refusal, fan-out dedupe/combined notice/notify-only, relay qualify/offline/
  poll reply, cancel ownership/terminal, durable reaction store actions/live event, loopback axum
  fake peer HTTP roundtrip, and bot-chain hop-cap/human-exemption through `message_agent`.
- `crates/sqlite/src/message_reactions.rs`: row lookup/offset and reaction set/replace/retract/
  ownership tests.
- `crates/gateway/src/api_server/mod.rs`: Bot Chat session gate controls the messaging tool
  surface; unmanaged/explicit opt-in behavior preserved.
- `crates/rpc/tests/bot_relay.rs`: roster sync, outbox drain/replay/reply idempotence,
  delivery list, typed relay error codes and fail-closed `runtime_unavailable` deliver.
- `crates/cli/tests/bot_peer_dm.rs`: loopback stock API server peer DM, author forwarding, JSON
  output and unknown-peer refusal; existing CLI parity coverage updated for implemented `peer dm`.

## Remaining gaps
- Local teammate delivery admits a durable queued receipt into the target profile's Bot Chat
  mailbox but does not run the target profile's agent turn in-process (no multiplexed profile
  authority/worker pool in this port); a real gateway with a single served profile therefore
  leaves local teammate deliveries queued until an external owner settles the receipt.
- Desktop socket/relay consumer (`roster.sync`/`outbox.drain` Desktop side), `bot_relay.deliver`
  forwarding to a live target profile authority, background process spawning/waiters and wake
  injection into the sender's Bot Chat are not ported; delivery poll/status is explicit and
  in-process.
- Peer asynchronous run control (`hermes peer run/status/stop`) and peer `/v1/runs` routing are not
  ported; `peer dm` is synchronous.
- Bot-to-bot chain/hop loop guard (`agent/bot_chain.py` / `crates/tools/src/messaging/chain.rs`:
  runtime hop cap, identical-ask dedupe, notify-only reply rule, `[no reply needed]` marker,
  envelope hops, release-on-failed-send, chain carry and `gateway.bot_loop_guard` settings incl.
  cooldown stale sweep) is enforced by `message_agent`; remaining: review-fork machinery-display
  exemption and per-session re-binding through every compression path beyond `carry_bot_chain`.
- Message reaction `seen` acknowledgement/`message.react` RPC and `take_unseen_reactions` were not
  ported; reactions are stored and emitted as `message.reaction` events only. The desktop
  `display.message_reactions` Settings toggle is not consulted by the gateway tool gate.
- Local target receipts do not implement automatic transient-failure retry admission/retry
  identities (`retry_admission_id`), staged repair/lineage handling or refusal tombstones; the
  bounded receipt surface covers queued/claimed/settled/failed/cancelled/ambiguous states.
- Peer gateway `/api/peer/...` dashboard pass forwarding, room-member relay routes and profile
  prefix for non-served profiles remain outside this slice.
