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
  `bot_relay.roster.sync`, `bot_relay.outbox.drain`, `bot_relay.reply`,
  `bot_relay.deliver` (bounded fail-closed authority refusal), `bot_delivery.list`,
  `session.activate`, `session.status`, `session.active_list`,
  `session.title`, `session.set_hidden`, `session.archive`,
  `session.most_recent`, `session.history`, `session.usage`,
  `session.stats`, `session.undo`, `session.cwd.set`,
  `session.interrupt`, `session.steer`,
  `session.redirect`, `session.close`, `session.delete`,
  `session.events.since`, `session.events.stats`, `session.branch`,
  `session.branch_whole`, `session.branch_stored`, `session.fork` (port alias
  of `session.branch`), `session.mutate` (model/reasoning/branch/rewind/
  rename/archive/workspace subset), `session.control.read`/`session.control`
  (goal/subgoal subset), `config.get`/`config.set` (model/reasoning/busy/
  theme/skin/personality/auto_resume_recent subset), `config.show`, `profiles.list`, `model.options`, `tools.list`,
  `toolsets.list`, `skills.manage` (list/inspect), `skills.reload`,
  `commands.catalog`, `command.resolve`, `command.dispatch` (ported subset),
  `complete.slash`, `complete.path` (bounded local filesystem subset),
  `slash.exec` (ported subset), `prompt.submit`,
  `approval.pending`, `approval.received`, `approval.respond`, and hosted-room
  `groups.capabilities`, `groups.list`, `groups.create`, `groups.state`, `groups.send`,
  `groups.rename`, `groups.context`, `groups.log`, `groups.disband`, `groups.stop`,
  `groups.continue`, `groups.retry`, `groups.approve` (exact-coordinate/fail-closed without a
  live waiter), `groups.discard`, `groups.peer.invite`, `groups.peer.revoke`,
  `groups.peer.register`, `groups.attachment.upload`, `groups.attachment.download`,
  `groups.authority.claim` and `groups.driver` (lease/task state machine over SQLite; see
  `crates/rpc/src/groups.rs` and `crates/rpc/src/groups_discussion.rs`).
- Background subagent methods (`subagent.list`/`roster`/`tail`/`steer`/
  `interrupt`/`continue`): live registry snapshots plus persisted SQLite status
  records, bounded transcript tails, steering queues and hard interrupts,
  owner-scoped by parent session; `subagent.roster` reports live counts per
  session.
- Server→client JSON-RPC requests (`server_requests.rs`): `approval`,
  `clarify`, `sudo`, `secret`, `vault.unlock_prompt`, `vault.save_login`,
  `vault.code` share one `srq-<12 hex>` id space, are pinned to the answerable
  client connection (`client.capabilities {server_requests: true}`), validate
  their result shape/choice/map values, and resolve through ordinary response
  frames (or `request.answer` / `approval.respond`). Timeouts, that client's
  disconnect, `session.interrupt` and `session.close` withdraw the request
  fail-closed and emit one `request.cancel` event (replayed by the event ring
  with a seq); late/invalid/foreign-peer responses are dropped. Unanswered
  requests are returned in `session.resume` (`open_requests`,
  `pending_approval`, status `waiting`) and `session.events.since`
  (`open_requests`). Batch clarify supports editable `clarify.lock` answers,
  prefill snapshots, partial answers on timeout and cancel-all responses.
- `ProfileBackend` wires the real runtime/tool prompt hooks: the clarify tool
  emits `clarify` requests, `terminal`/`write_file`/`patch` approvals emit
  `approval` requests after `SessionApprovals` (permanent grants in SQLite),
  and the configured `approvals.timeout`/`agent.clarify_timeout` bound waits.
  `PromptClient::prompt_value` exposes the sudo/secret/vault one-string prompt
  transport to hosts and tests. The profile workspace enables the configured
  `file`/`terminal`/`code_execution` toolsets.
- Chat events: `gateway.ready`, `message.start`, `message.delta`,
  `tool.start`, `tool.complete` (runtime TurnEvent only exposes call
  id/name), `todo.updated` (history-derived snapshot emitted at turn
  completion when a todo result exists), `message.complete` (text, usage,
  context gauge fields, status, error, recoverable, response_previewed) and
  per-session replay. `session.create`/`session.resume` attach `todo_state`
  when history contains a todo snapshot.
- `ProfileBackend` drives the existing `hermes-runtime` turn loop
  (`run_turn_steered`), `hermes-sqlite::SqliteSession`,
  `hermes-providers::ChatModel` (profile route or scripted `FixtureModel`),
  `hermes-tools::Tools` and the profile system prompt/tool pin helpers.

## Behavioral gaps within implemented methods

- The server serves one profile root; `profile` is accepted but not used to
  route to another profile (upstream app-global multi-profile hosting).
- No auth/tickets, WebSocket subprotocol negotiation or `client.capabilities`
  persistence (`client_activity` is always false). `client.capabilities`
  advertises only the supported server-request subset (approval/clarify/secret/
  sudo/vault prompts), not upstream's desktop window/preview/tour/theme bridges.
- Server requests fail closed on disconnect instead of staying open across a
  reconnect: upstream keeps a request open and re-delivers it from
  `open_requests`, while this port cancels it (`request.cancel` reason
  `shutdown`) and the awaiting tool returns the unavailable/denied result.
  Approval payloads are simplified (`command`/`description` both come from the
  runtime description; no command-redaction helper, approval queue coalescing,
  `/approve all` queue, `approval.cancelled` broadcast or desktop
  `NOT_SHOWN_CODE` window decline quorum). `vault.save_login` is wire-supported
  and the TUI answers it with a two-step identifier/password card and the
  structured JSON string; no current tool invokes the sudo/secret/vault prompt
  hooks (the terminal tool still reads `SUDO_PASSWORD` from the profile env
  and vault tools are unported).
- Clarify `owner` routing, batch answer locks in a separate authority and
  clarify timeout config parity beyond `agent.clarify_timeout` are not ported.
- A live session ID equals its stored ID (upstream mints a fresh runtime ID on
  resume); the SQLite session lease is opened per turn rather than held for the
  live session lifetime.
- `session.create` still rejects non-empty seed `messages` and
  `parent_session_id` (use `session.branch`/`session.branch_whole`/
  `session.branch_stored`); `cols`, `cwd_explicit`, `fast`, `service_tier`,
  `close_on_disconnect`, `hidden`, `room_plumbing` and
  `follow_profile_config` are accepted and ignored. `reasoning_effort` is
  validated/consumed by the turn model, and `idempotency_key` plus pending
  title/model/provider/cwd/source are supported. Branch/fork children persist
  immediately with `parent_session_id` and `_branched_from`, copy visible
  user/assistant text only (tool rows, reasoning sidecars and display metadata
  are not copied) and derive `"<parent title> (branch)"` titles with numeric
  dedup; `session.branch` requires a live parent, `session.branch_stored`
  reads the stored parent, and `session.fork` is a non-upstream alias.
- `config.get`/`config.set` cover `model` (name plus optional `--provider`/
  `--session` tokens), `reasoning`, `busy`, `show_reasoning`, plus the bounded
  `theme` (`display.tui_theme` read/write), `skin` (`display.skin` read/write),
  `personality` (`display.personality` normalized read/write) and
  `auto_resume_recent` (`display.tui_auto_resume_recent` read) keys;
  model/reasoning changes are session-scoped, take effect on the next turn
  (deferred while running), emit `session.info`, and persist
  `model`/`model_config` when the session row exists. Other upstream config
  keys and slash flag semantics (`--once`, `--global`, `--reasoning` on
  `/model`, picker/refresh) remain unported.
  `session.mutate` accepts model/reasoning/branch/rewind but ignores
  `request_id`/`expected_revision`/`expected_generation` fencing.
- `session.list`: store-backed human-facing rows only; `include_hidden` now
  filters the store's hidden flag and row projections include `hidden`
  (archived rows stay out by default), but `started_at` uses the store's
  last-active timestamp, parent/lineage (`_lineage_root_id` is null) /
  `resolved_id` are not projected, and the canonical `session.list` stored
  query/cursor/workspace/picker page is not exposed. `session.most_recent`
  folds store errors into `session_id: null` and skips `source=unknown` guards
  like upstream.
- `session.title`, `session.set_hidden`, `session.archive` and
  `session.workspace.move` persist the addressed SQLite row (and create a
  metadata row for a live draft); archive/hidden flags are not cascaded across
  a compression lineage, and there is no legacy pin RPC (`pinned` is read from
  imported/CLI state only). `session.cwd.set` rejects while a turn is running.
- `session.history` projects the live transcript (falling back to stored active
  rows), without upstream's durable `row_id`/display metadata fields.
  `session.usage`/`session.stats` read `session_metadata` counters and model
  config; cost/rate-limit/plan gauges, per-route usage rows, compressions and live
  subagent counts remain absent. `session.stats` now includes the shared local context
  breakdown/budget (`context_breakdown`, `context_budget`, effective
  `context_length` = policy length) but not upstream's full desktop context
  panel or prompt-cache line; `message.complete` copies the bounded context
  gauge fields so clients update without a poll. `session.undo` maps to the
  SQLite soft-delete rewind (one turn, or `/undo N` via `session.mutate`/
  `slash.exec`), returns `prefill`/`turns_undone`/`intent` and an optional
  checkpoint `undo_hint`. `session.activate` only attaches to a live session.
- `session.compress` remains unported (the TUI `/compress --preview`/focus/here
  forms send a `session.compress` seam that answers `-32601` here; bare
  `/compress` keeps the explicit unsupported output), and `prompt.submit`
  truncation/rewind fields still fail closed with an explicit unsupported
  error.
- `session.resume`: cold/live snapshots only; `lazy`, `defer_history` and
  `eager_build` are accepted and ignored. `open_requests`,
  `pending_approval` and a history-derived `todo_state` are projected and a
  waiting prompt makes status `waiting`; `inflight`, `queued` and
  `auto_continue` remain absent/null. Todo updates are emitted at turn
  completion (`todo.updated`), not per tool call mid-turn because
  `tool.start`/`tool.complete` runtime events still expose only call id/name.
  While a turn runs, the snapshot carries the last completed transcript, not
  live deltas.
- `prompt.submit`: busy admission honors `queued: true` or
  `display.busy_input_mode` `queue` (bounded server FIFO drained after the
  turn) and `steer` (`SteerQueue`, status `steered`); the default `interrupt`
  mode preserves the existing `4009 session busy` refusal because the runtime
  has no active-turn redirect primitive. `session.redirect` maps to the steer
  queue (`redirected`) and rejects when idle rather than truly redirecting.
  Truncation/rewind fields answer an explicit unsupported error.
  `display_kind`, `surface`, voice fields, attachments and images are accepted
  and ignored.
- `tool.start`/`tool.complete` omit call arguments, result previews, durations
  and todo snapshots because the runtime `TurnEvent` carries only call id/name.
- `session.delete` only deletes SQLite rows (no transcript/media directory
  cleanup or onboarding cleanup); active-session refusal code `4023` and
  missing-row `4007` match upstream. `session.close` matches upstream's
  `{closed: bool, messages: []}` shape but omits plugin finalize messages.
- `session.status` returns a bounded text summary (session/title/model/provider/
  cwd/message count/status/token totals); upstream's full rendered `/status`
  (context, billing, egress, goals, MCP, etc.) is not ported. `config.show`
  renders the model/agent/environment sections from the profile config with a
  masked API key; `profiles.list` lists the launch state root only (no
  cross-profile previews/install id/avatar/ui_meta); `model.options` reports a
  static provider catalog with env-credential auth flags and does not probe
  live model catalogs or pricing.
- `tools.list`/`toolsets.list` report the port's registry toolsets and
  `platform_toolsets` enable state, not deferred `tool_search` or MCP/plugin
  tools. `skills.manage` supports `list` and `inspect` from the profile skills
  dir; hub `search`/`browse`/`install` answer `4017`, and `skills.reload` is a
  rescan summary with no persistent diff cache. `commands.catalog` advertises a
  bounded subset of commands this backend actually executes plus configured
  `quick_commands` pairs and discoverable skills (`pairs`/`skills`;
  quick/plugin/bundle discovery beyond config quick commands remains absent),
  `command.resolve`/`complete.slash` cover that subset including quick/skill
  entries, `complete.path` lists local filesystem entries relative to the
  client/session cwd (directories, `~`/`./`/absolute prefixes, `@` directives
  and `@file:`/`@folder:` context paths, max 30 items) without upstream's
  git/fuzzy workspace walk, plugin `@<prefix>:` providers or remote
  terminal-backend listings, and `command.dispatch`/`slash.exec` handle the
  ported built-ins (status/usage/history/title/undo/model/reasoning/busy/
  config/profile/tools/toolsets/help/memory/skills/goal), configured quick
  commands (`alias`/`exec` with scrubbed env, 30 s timeout and redacted output)
  and skill commands (directive payloads with the loaded skill body), without
  spawning upstream's slash worker or plugin command processes.
- `bot_relay.*` / `bot_delivery.list` are wired to the shared file relay store and delivery
  receipts (`docs/parity/BOT_MODE_PEER_MESSAGING_PARITY.md`). `bot_relay.deliver` validates the
  envelope id/profile/message and answers the typed `runtime_unavailable` refusal for a live
  target profile because this port has no long-lived target-profile authority process.
- Goal support is a bounded persisted subset: `slash.exec /goal` and
  `session.control`/`session.control.read` persist and mutate the `goal:<id>`
  `state_meta` JSON (create/show/status/pause/resume/clear, subgoals and the
  goal control snapshot/update event). The auxiliary-judge loop, automatic
  turn continuation, completion contracts, quality gates, wait barriers,
  loop and heartbeat state/actions remain unported (`loop.*`/`heartbeat.*`
  control actions answer `4004`).
- System prompt refresh epochs and full prompt identity/rebuild semantics are
  simplified; stored prompts are reused and first-turn prompts pinned.
- `gateway.ready` advertises the configured skin name
  (`skin: {"name": <display.skin|"default">}`, no built-in color/branding map)
  and `change_events: true`; the only change push is the `groups.changed` seam
  emitted for hosted-room/task mutations (no `skin.changed` broadcast, skin
  watcher, workspace file watcher, usage ticker, background review,
  compression or turn auto-continue).
- `groups.*` is a bounded local-store implementation: `groups.capabilities`
  advertises the shared RoomLink catalog when the installation secret is
  available, RPC/HTTP grants share `hermes_rpc::roomlink`, peer routes are
  probed over loopback/HTTPS and persisted, attachments upload/commit/download,
  room context, Stop/Continue/Retry/Discard, `groups.changed` push events and a
  pure Discussion planner module (`groups_discussion`) are present. Still
  open: the hosted-room service worker/lease keeper and publication plans,
  live approval-waiter resolution for `groups.approve` (currently fail-closed),
  peer run HTTP dispatch/stop/approve and network route revocation, target
  member-id storage in driver tasks (member matching uses target_profile),
  `groups.send` driver start, replication (`groups.replicate`, `replica_state`,
  `promote`, `demote`), and driver wall-clock usage without a route clock seam
  (`groups.driver` remains an extension beyond upstream's wire methods).

## Unported upstream methods (answer `-32601`)

Inventory methods not registered by this crate:

`billing.state`,
`billing.step_up`,
`browser.manage`, `cli.exec`, `client.activity`,
`clipboard.paste`, `connection.respond`, `connectors.accounts`,
`connectors.accounts.remove`, `connectors.accounts.rename`,
`connectors.catalog`, `connectors.connect`, `connectors.list`,
`connectors.operation.status`, `connectors.operation.wake`,
`connectors.policy.get`, `connectors.policy.set`, `connectors.tools`,
`delegation.pause`, `delegation.status`, `diagnostics.share_nous`,
`display.install`, `display.lease.acquire`, `display.lease.release`,
`display.observe`, `display.start`, `display.status`, `display.stop`,
`display.switchSandboxImage`, `display.thumbnail`, `file.attach`,
`free_tier.ack_notice`, `free_tier.challenge_result`, `free_tier.claim_nudge`,
`free_tier.provision`, `free_tier.status`,
`handoff.fail`, `handoff.state`, `i18n.catalog`, `i18n.languages`,
`image.attach`, `image.attach_bytes`, `image.detach`, `image.generate`,
`image.render`, `input.detect_drop`, `llm.oneshot`, `machine.facts`,
`model.disconnect`, `model.save_key`, `onboarding.set_run`,
`onboarding.skip`, `onboarding.start`, `onboarding.state`, `paste.collapse`,
`pdf.attach`, `pet.cancel`, `plugins.catalog.lookup`, `preview.restart`,
`profiles.create`, `project.facts`, `prompt.background`, `prompt.btw`,
`session.compress`, `session.foreign.import`, `session.foreign.list`,
`session.foreign.preview`, `setup.runtime_check`, `setup.status`,
`shared_metrics.*`, `shell.exec`, `spawn_tree.list`,
`spawn_tree.load`, `spawn_tree.save`, `subscription.preview`,
`system.battery`, `vault.add`, `vault.list`, `vault.lock`,
`vault.preview.fill`, `vault.remove`, `vault.source.set`, `vault.sources`,
`vault.unlock`, `verification.status`, `voice.record`, `voice.toggle`,
`voice.tts`, `wake.feed`, `wake.pause`, `wake.resume`, `wake.start`,
`wake.status`, `wake.stop`.
