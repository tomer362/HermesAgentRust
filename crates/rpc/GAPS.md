# hermes-rpc parity notes and explicit gaps

Upstream source: `tui_gateway/` at pinned `403e21026342e4fb5856fee10926213e10b9e678`,
primarily `transport.py`, `ws.py`, `rpc_dispatch.py`, `server.py`,
`methods_session.py`, `methods_session_interrupt.py`, `methods_prompt.py`,
`event_replay.py`, `contracts/registry.py`, `contracts/liveness.py`,
`contracts/events.py` and `contracts/sessions.py`.
See `docs/parity/RPC_EXTENDED_METHODS_PARITY.md`, `docs/parity/RPC_REMAINING_SLICE2_PARITY.md`,
`docs/parity/RPC_REMAINING_SLICE3_PARITY.md` and `docs/parity/RPC_REMAINING_SLICE4_PARITY.md`
for the slice notes.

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
  `session.activate`, `session.status`, `session.active_list`,
  `session.title`, `session.set_hidden`, `session.archive`,
  `session.most_recent`, `session.history`, `session.usage`,
  `session.stats`, `session.undo`, `session.cwd.set`, `session.workspace.move`,
  `session.interrupt`, `session.steer`,
  `session.redirect`, `session.close`, `session.delete`,
  `session.events.since`, `session.events.stats`, `session.branch`,
  `session.branch_whole`, `session.branch_stored`, `session.fork` (port alias
  of `session.branch`), `session.mutate` (model/reasoning/branch/rewind/
  rename/archive/workspace subset), `session.control.read`/`session.control`
  (persisted goal/subgoal/gate/wait-barrier/loop/heartbeat subset),
  `config.get`/`config.set` (model/reasoning/busy/theme/skin/personality/
  auto_resume_recent/indicator/battery subset), `config.show`, `profiles.list`, `model.options`, `tools.list`,
  `toolsets.list`, `skills.manage` (list/inspect), `skills.reload`,
  `commands.catalog`, `command.resolve`, `command.dispatch` (ported subset),
  `complete.slash`, `complete.path` (bounded local filesystem subset),
  `slash.exec` (ported subset incl. `/compress` and skill expansion),
  `prompt.submit`, `prompt.btw`, `prompt.background`,
  `session.compress`, `session.foreign.list`/`preview`/`import`,
  `spawn_tree.save`/`list`/`load`, `project.facts`, `verification.status`,
  `machine.facts`, `setup.status`, `setup.runtime_check`, `paste.collapse`,
  `approval.pending`, `approval.received`, `approval.respond`,
  `clarify.lock`, `request.answer`,
  `subagent.list`, `subagent.roster`, `subagent.tail`, `subagent.steer`,
  `subagent.interrupt`, `subagent.continue` (port extension; background
  registry/live controls over SQLite),
  `bot_relay.roster.sync`, `bot_relay.outbox.drain`, `bot_relay.reply`,
  `bot_relay.deliver` (bounded fail-closed authority refusal), `bot_delivery.list`,
  `rollback.list`, `rollback.diff`, `rollback.restore`,
  `mcp.catalog`, `mcp.servers.list`/`add`/`set_api_key`/`test`/`remove`/`status`,
  `mcp.servers.oauth.start`/`poll`/`cancel`/`callback`, and port extensions
  `mcp.interactive.pending`/`respond`/`cancel` (lazy MCP schema startup,
  supervisor and interactive host seam),
  `vault.list`, `vault.sources`, `vault.source.set`, `vault.unlock`,
  `vault.lock`, `vault.add`, `vault.remove`, `vault.preview.fill`
  (`crates/rpc/src/vault.rs`; local ChaCha20-Poly1305 vault and external
  manager runtime), and hosted-room
  `groups.capabilities`, `groups.list`, `groups.create`, `groups.state`, `groups.send`,
  `groups.rename`, `groups.context`, `groups.log`, `groups.disband`, `groups.stop`,
  `groups.continue`, `groups.retry`, `groups.approve` (live exact-coordinate waiter),
  `groups.discard`, `groups.peer.invite`, `groups.peer.revoke`,
  `groups.peer.register`, `groups.attachment.upload`, `groups.attachment.download`,
  `groups.authority.claim`, `groups.replicate`, `groups.replica_state`, `groups.promote`,
  `groups.demote` and `groups.driver` (lease/task state machine over SQLite; see
  `crates/rpc/src/groups.rs`, `groups_discussion.rs`, `groups_approval.rs` and
  `groups_service.rs`).
- Slice 2 bounded local/seam surfaces (see `docs/parity/RPC_REMAINING_SLICE2_PARITY.md`):
  `clipboard.paste`, `image.attach`, `image.attach_bytes`, `image.detach`,
  `input.detect_drop`, `file.attach`, `pdf.attach` (injectable clipboard/PDF seams, profile
  images/attachments staging, workspace refs), `projects.*` (list/get/create/update/delete/
  archive/add_folder/remove_folder/set_active/set_primary/for_cwd/discover_repos/record_repos/
  tree/project_sessions over the shared `projects.db` store), `i18n.languages`/`i18n.catalog`
  (bundled table + profile overlays + enabled plugin locale packs), `onboarding.state`/
  `set_run`/`start`/`skip`, `shell.exec` (guard/hardline blocking, scrubbed env, 30 s timeout,
  force redaction, injectable executor), `process.list`/`kill`/`stop` (runner process-registry
  seam), `runtime.describe`, `voice.toggle`/`record`/`tts` and `wake.*` (injectable audio
  backend, ownership/lease state), `display.*` (injectable runtime, takeover lease, minted
  viewer ids, `display.lease` events), `connectors.*`/`connection.respond` (injectable hosted
  connector registry with typed fail-closed refusals), `billing.*`/`subscription.*`/`usage.bars`
  (fail-open envelopes with injectable portal backend), `cron.manage` plus canonical
  `cron.submit`/`status`/`cancel`/`recover` over the durable admission ledger, `plugins.list`/
  `manage`/`catalog.lookup` (local plugin discovery/toggle/settings/remove + local catalog),
  `model.save_key`/`model.disconnect` (profile `.env` + auth store clearing), `browser.manage`
  (CDP URL status/connect/disconnect seam), and `client.activity` (validated report accepted
  without presence storage; `client.capabilities.client_activity` stays false).
- Slice 3 bounded local/seam surfaces (see `docs/parity/RPC_REMAINING_SLICE3_PARITY.md`):
  canonical session extras `session.info`, `session.transcript`, `session.context_breakdown`,
  `session.account_usage`, `session.export`, `session.save`, `session.prune`, `session.detach`,
  `session.automation`, `terminal.resize`, `rollback.session_diff`, `clarify.respond`,
  `command.observe`; activity `message.react`, `insights.get`; profiles `profiles.create`,
  `profiles.describe`, `profiles.configure`, `profiles.get_asset`, `profiles.set_asset`;
  tools/config/CLI `tools.show`, `tools.configure`, `reload.env`, `reload.mcp`,
  `llm.oneshot`, `cli.exec`, `agents.list`; free tier `free_tier.status`/`provision`/
  `ack_notice`/`claim_nudge`/`challenge_result` (plus `billing.state` local override when a
  guest trial is active); shared metrics `shared_metrics.status`/`set`/`slash_command`/
  `startup_latency`/`update_run`/`desktop_feature_use`/`desktop_friction`/`desktop_onboarding`/
  `desktop_dislike`/`desktop_daily`/`desktop_long_frames`; host `system.battery`,
  `diagnostics.share_nous`; delegation/handoff `delegation.status`, `delegation.pause`,
  `handoff.request`, `handoff.state`, `handoff.fail`; image `image.generate`, `image.render`.
- Slice 4 remaining contract methods (see `docs/parity/RPC_REMAINING_SLICE4_PARITY.md`):
  learning `learning.frames`/`detail`/`delete`/`edit`; Inbox `inbox.list`/`inbox.read`;
  prompt admission controls `prompt.receipt`/`cancel`/`resolve_unknown`/`steer_queued`/
  `replace_queued`; pets `pet.cancel`/`cells`/`disable`/`export`/`gallery`/`generate`/
  `generate.status`/`hatch`/`info`/`info.meta`/`remove`/`rename`/`scale`/`select`/`thumb`;
  workers `worker.register`/`adopt`/`persist`; queue producers `a2a.forward`, `kanban.run`;
  and `preview.restart`.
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

- **Parity audit**: the pinned upstream `tui_gateway` handlers/contracts expose
  294 contract-declared method names (excluding the `plugin.{plugin_id}.{name}`
  namespace pattern; the generated `rpc_methods.tsv` only captures 148 static
  `@method(...)` decorators). This crate implements all 294 upstream names
  (core/extended slices, hosted-room replication, slice 2, slice 3 and the
  remaining 32 in slice 4) plus port extensions (`gateway.ping`, `session.fork`,
  `session.stats`, `subagent.continue`, `mcp.interactive.*`, `groups.driver`).
  No contract-listed method answers `-32601` any more; the bounded behavior and
  fail-closed seams of the final slice are documented below. Inventory row
  statuses are tracked in `PORT_SPEC/inventory/rpc_methods.tsv` (PORT_SPEC edits
  remain intentionally deferred).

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
  structured JSON string; vault RPC/tools are implemented (`crates/rpc/src/vault.rs`
  and `crates/config/src/vault/`), but no current terminal flow invokes the
  sudo/secret prompt hooks (the terminal tool still reads `SUDO_PASSWORD` from
  the profile env and browser/dashboard vault unlock prompt cards remain bounded).
- Clarify `owner` routing, batch answer locks in a separate authority and
  clarify timeout config parity beyond `agent.clarify_timeout` are not ported.
- A live session ID equals its stored ID (upstream mints a fresh runtime ID on
  resume); the SQLite session lease is opened per turn rather than held for the
  live session lifetime.
- `session.create` accepts non-empty seed `messages` (user/assistant rows;
  system seeds and `display_kind: "hidden"` are skipped because the runtime
  `Message` enum has no system/display metadata variant) and persists seeded
  rows immediately through `seed_session`. `parent_session_id` records the
  parent in the live state (and persists it when seeds are present), derives a
  `"<parent title> (branch)"` title when none is given, and carries the
  parent's stored system prompt when available; unknown parents are accepted
  without validation. `cols`, `cwd_explicit`, `fast`, `service_tier`,
  `hidden`, `room_plumbing` and `follow_profile_config` are accepted and
  ignored. `reasoning_effort` is validated/consumed by the turn model, and
  `idempotency_key` plus pending title/model/provider/cwd/source are supported.
  Branch/fork children persist immediately with `parent_session_id` and
  `_branched_from`, copy visible user/assistant text only (tool rows, reasoning
  sidecars and display metadata are not copied) and derive
  `"<parent title> (branch)"` titles with numeric dedup; `session.branch`
  requires a live parent, `session.branch_stored` reads the stored parent, and
  `session.fork` is a non-upstream alias.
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
- `session.compress` is ported through the shared runtime manual-compress core
  (`hermes_runtime::manual_compress`, also used by CLI `/compress`):
  `ProfileBackend` resolves the profile config/auxiliary compression route,
  summarizes via the configured or main model with fallback, persists the
  compaction guard and `compactions` record, updates the live transcript and
  emits `session.info`; `/compress [here N | focus | --preview]` is wired.
  Differences: busy detection only checks the live session (`4009`), there is
  no cross-process compression-lock row/lock_held reply, no session-key
  rotation/lineage split or post-compress system-prompt rebuild, compression of
  an unpersisted draft updates only live state, `session.compress` on `--preview`
  returns an extension `status: "preview"`/`preview_lines`, and `prompt.submit`
  truncation/rewind fields still fail closed with an explicit unsupported error.
- `session.resume`: cold/live snapshots only; `lazy`, `defer_history` and
  `eager_build` are accepted and ignored. `open_requests`,
  `pending_approval`, `todo_state`, `inflight` (user/assistant/streaming while
  a turn is live) and `queued` (front queued prompt) are projected, and a
  waiting prompt makes status `waiting`; `auto_continue` is always null
  (crash turn-marker recovery/auto-continue is unported). Failed turns are not
  retained in `inflight` for reconnect replay. Todo updates are emitted at turn
  completion (`todo.updated`), not per tool call mid-turn because
  `tool.start`/`tool.complete` runtime events still expose only call id/name.
  While a turn runs, the snapshot's completed transcript still carries the last
  committed rows, while `inflight` carries the live partial text.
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
  missing-row `4007` match upstream, and `on_session_delete` hooks fire.
  `session.close` returns upstream's `{closed, messages}` shape and invokes plugin
  `on_session_finalize` hooks (plus `on_session_end` when the session was running)
  through the shared `ProfileHookRuntime`/shell-hook path (result string/`message`
  fields become `messages`); automatic reap/disconnect paths and memory commit remain
  outside this hook.
- `session.status` renders a richer bounded summary (session/title/model/
  provider/reasoning/cwd/branch/messages/status/created/last activity/tokens/
  cache/api calls/total/cost/context/compressions/configured MCP servers);
  upstream's full rendered `/status` (egress, project info, billing, host
  details, goals/loops sections) is not ported. `config.show`
  renders the model/agent/environment sections from the profile config with a
  masked API key; `profiles.list` lists the launch state root only (cross-profile
  previews and install id remain simplified; `ui_meta`, `_ui_meta_revisions` and
  `has_avatar` are now projected by the slice 3 profile helpers); `model.options`
  reports a static provider catalog with env-credential auth flags and does not
  probe live model catalogs or pricing.
- `tools.list`/`toolsets.list` report the port's registry toolsets and
  `platform_toolsets` enable state, not deferred `tool_search` or MCP/plugin
  tools. `skills.manage` supports `list` and `inspect` from the profile skills
  dir; hub `search`/`browse`/`install` answer `4017`, and `skills.reload` is a
  rescan summary with no persistent diff cache. `commands.catalog` advertises a
  bounded subset of commands this backend actually executes plus configured
  `quick_commands` pairs and discoverable skills (`pairs`/`skills`;
  plugin/bundle discovery beyond config quick commands remains absent),
  appends discoverable skills to `pairs`/`skills` like upstream and expands a
  skill name invoked through `slash.exec`/`command.dispatch` into a bounded
  `{"type":"send"}` prompt containing the skill body, instruction and a
  display projection (no stacked skills, bundles, skill config blocks or
  plugin skills), `command.resolve`/`complete.slash` cover that subset
  including quick/skill entries, `complete.path` lists
  local filesystem entries relative to the client/session cwd (directories,
  `~`/`./`/absolute prefixes, `@` directives and `@file:`/`@folder:` context
  paths, max 30 items) without upstream's git/fuzzy workspace walk, plugin
  `@<prefix>:` providers or remote terminal-backend listings, and
  `command.dispatch`/`slash.exec` handle the ported built-ins
  (status/usage/history/title/undo/model/reasoning/busy/config/profile/tools/
  toolsets/help/memory/skills/goal), configured quick commands (`alias`/`exec`
  with scrubbed env, 30 s timeout and redacted output) and skill commands,
  without spawning upstream's slash worker or plugin command processes.
- `bot_relay.*` / `bot_delivery.list` are wired to the shared file relay store and delivery
  receipts (`docs/parity/BOT_MODE_PEER_MESSAGING_PARITY.md`). `bot_relay.deliver` validates the
  envelope id/profile/message and answers the typed `runtime_unavailable` refusal for a live
  target profile because this port has no long-lived target-profile authority process.
- Goal/loop/heartbeat support is a bounded persisted subset: `slash.exec /goal`,
  `session.control`/`session.control.read` persist and mutate goal/subgoal/gate,
  wait-barrier, loop and heartbeat state with control snapshots/events; the
  production auxiliary goal judge and CLI/RPC auto-continuation/idle drivers are
  wired (#313). Remaining gaps: gateway pollers/cross-process handoff,
  per-platform loop routes and completion/quality-gate edge cases are listed in
  `docs/parity/AUX_GOAL_DRIVERS_PARITY.md`.
- System prompt refresh epochs and full prompt identity/rebuild semantics are
  simplified; stored prompts are reused and first-turn prompts pinned.
- `gateway.ready` advertises `change_events: true` and a resolved skin payload
  from `display.skin` plus optional `<profile>/skins/<name>.yaml` fields;
  `config.get`/`config.set` support `skin` and emit a global `skin.changed`
  broadcast. `gateway.ready` also omits the resolved skin's light/dark color
  derivation engine (YAML values only). Change pushes remain `groups.changed`
  and `skin.changed`; no skin file watcher, workspace file watcher, usage
  ticker, background review, compression or turn auto-continue.
- Newly ported bounded methods: `session.foreign.list`/`preview`/`import`
  share `hermes_sqlite::foreign_sessions` with the CLI (Claude Code/Codex JSONL
  discovery, hashed handles, last-40/8k preview, idempotent origin import via
  `origin_json`; single-process import serialization only, no cross-process
  origin uniqueness constraint); `spawn_tree.save`/`list`/`load` mirror the
  per-session snapshot dir and `_index.jsonl` with root confinement (lexical
  and canonical checks); `project.facts` and `verification.status` project
  `hermes_sqlite::verification_evidence`; `machine.facts` reads local OS
  files/limited `sysctl` queries (no GPU-class/nvidia locale detection);
  `setup.status`/`setup.runtime_check` probe config/env/auth store/pool/custom
  provider credentials for the launch or a named profile path (no free-tier
  bootstrap/records, fallback-chain runtime resolution beyond the main
  route/any-provider scan, or Claude Code credential fallback); `paste.collapse`
  spills text under `<profile>/pastes`; `prompt.btw`/`prompt.background` run
  through an injectable `SideAgentRunner` seam (default one-shot
  `AuxiliaryTaskClient`, `/btw` renders the live transcript digest; no live
  agent fork/tools/persistence detachment), emitting `btw.complete`/
  `background.complete`.
- `groups.*` is a bounded local-store implementation: `groups.capabilities`
  advertises the shared RoomLink catalog when the installation secret is
  available, RPC/HTTP grants share `hermes_rpc::roomlink`, peer routes are
  probed over loopback/HTTPS and persisted, attachments upload/commit/download,
  room context, Stop/Continue/Retry/Discard, `groups.changed` push events and a
  pure Discussion planner module (`groups_discussion`) with `plan_publication` /
  `EventPlan` / `PublicationPlan`. Follow-up depth adds: hosted-room replica
  pages (`hermes_sqlite::hosted_room_replicas`) and wire methods
  `groups.replicate`, `groups.replica_state`, `groups.promote` and `groups.demote`;
  a transport-free service worker cycle + `LeaseKeeper` + idempotent publication
  writer (`crates/rpc/src/groups_service.rs`); live exact-coordinate approval
  waiters (`crates/rpc/src/groups_approval.rs`, projected in `groups.state`,
  resolved by `groups.approve`, withdrawn on Stop/Retry/Discard/Disband); and a
  scoped peer HTTP runs client (`crates/gateway/src/hosted_room/peer_http.rs`)
  for dispatch retry/stop/exact approve/close-admission. Still open: wiring the
  service worker loop into gateway startup for automatic task execution, peer
  run HTTP calls from the router/authority worker (client exists as a seam),
  network route revocation, target member-id storage in driver tasks (member
  matching uses target_profile), `groups.send` driver start, and driver
  wall-clock usage without a route clock seam (`groups.driver` remains an
  extension beyond upstream's wire methods).

## Slice 2 bounded implementation notes

- `clipboard.paste`, `image.attach`, `image.attach_bytes`, `image.detach`,
  `input.detect_drop`, `file.attach`, `pdf.attach`: staging uses `<profile>/images`
  and `<profile>/attachments` (or `<workspace>/.hermes/attachments` when
  `attachments.storage: workspace`), strict base64 + size caps, magic-byte image
  sniffing, exclusive collision-safe writes, workspace-relative `@file:` refs and
  injected clipboard/PDF seams. Attached images are tracked on the live session but
  are not yet injected into the model turn payload; `staged_upload` browser
  receipts fail closed as unavailable; PDF page rendering uses `pdftoppm` when on
  PATH or an injected renderer; no `image.generate`/`image.render`.
- `projects.*`: uses the shared `projects.db` store in
  `hermes_tools::desktop_project` plus read-only session tree queries in
  `hermes_sqlite::workspace_roots`; git probes read `.git` metadata (no git
  subprocess); repo scan walks policy roots to a bounded depth (8) and cap 500;
  profile switching is not multiplexed (one profile root per server).
- `i18n.languages`/`catalog`: bundled language table is a static copy of upstream
  `agent/i18n_languages.py`; overlays are `<profile>/locales/*.yaml`; plugin packs
  come from enabled local plugins with `provides_locales`/`locales/`; no live
  remote plugin discovery or bundled locale YAML files are loaded.
- `onboarding.*`: config flags (`onboarding.run`/`step`/`seen.profile_build_offered`)
  live in the launch profile's `config.yaml`; run records reuse
  `hermes_tools::setup_beat` JSON files under `<profile>/onboarding/`. Opening-turn
  submission, first-chat welcome-trial claims, fresh-install probe markers,
  sessionless run retirement and setup-card cancellation are not ported; creating
  the onboarding chat does not persist a stored row until its first turn.
- `shell.exec`: runs through the shared terminal guard (hardline/dangerous refusal),
  scrubbed child env, 30 s timeout, force redaction and output tails; default cwd
  is the profile root (not a per-session workspace) and only `ShellExecutor` hosts
  can override execution. `process.*` projects the `TurnRunner` process-registry
  seam (implemented by `ProfileBackend`); `runtime.describe` reports static
  canonical capabilities/create descriptor/skin.
- Voice/wake: runtime flags/state are per server process (not `HERMES_VOICE` env),
  the default `VoiceBackend` fails record/TTS closed with upstream module errors
  and reports wake unavailable; injected backends exercise record/TTS/wake/feed.
  Wake detection (`wake.detected`), transcript/TTS streaming and sessions' own
  `/voice` mode writers are not ported.
- `display.*`: runtime/install/thumbnail/sandbox-image/observe readiness are an
  injectable `DisplayBackend` seam (default reports unsupported host); lease,
  per-connection minted viewer ids, 12-hex viewer hash, single-use ticket strings
  and `display.lease` broadcasts are in-process (tickets are not redeemable by a
  WebSocket display bridge; no Xvnc/Xfce process management).
- Connectors: hosted portal/gateway is an injectable `ConnectorRegistry`; the
  default fails closed with upstream `4000/4001/4002/4004/4031/4032/5034` refusal
  envelopes and `{available:false, connectors:[]}` list. No credential/guest
  identity minting or live operation watcher is built in.
- Billing/subscription/usage: fail-open envelopes and request validation match
  upstream. The default `BillingBackend` (`crates/rpc/src/billing_portal.rs`
  `ProfileBillingBackend`) reads `/api/billing/state` and `/api/billing/subscription`
  through the injectable `BillingPortal` seam, serializes role/card/cap/auto-reload/
  tier/current-subscription shapes, and attaches `usage` + window `plan_usage` from
  the normalized Nous Portal account snapshot cache; `usage.bars` reads the same
  normalized snapshot cache. Logged-out/failed reads keep the existing fail-open
  envelopes. Billing write/action routes (`billing.charge`, `subscription.*` etc.)
  still delegate to `BillingBackend::call` (default typed invalid-token envelope),
  and `HttpBillingPortal` never refreshes tokens.
- `cron.manage` delegates to the shared `cronjob_manage` tool store; canonical
  `cron.submit/status/cancel/recover` admit/observe records in the durable
  `gateway_admissions` ledger and `state_meta` request mapping. The in-process
  scheduler/turn executor is not attached, so submitted admissions stay `queued`
  until an owner turns/reaps them and `cancel` just settles the row.
- `plugins.list`/`manage` discover local profile plugins, toggle enable/disable,
  persist non-secret `config_schema` settings, remove user installs with metadata,
  and support offline `auto_update`/`check`. Network/git install, update, inspect
  and desktop-plugin install/remove fail closed with `5026`; `plugins.catalog.lookup`
  reads local `plugin-catalog/*.yaml` + `removed.yaml` only (no live catalog fetch).
- `model.save_key` writes the provider's env key to the profile `.env` and returns
  a refreshed inventory row; `model.disconnect` removes provider env vars and
  `auth.json` provider/pool entries. Stale config.yaml mirrors and process-wide
  env export are not updated (single-profile launch semantics).
- `browser.manage` validates/normalizes CDP URLs and tracks a per-server override
  with `BrowserController` status/connect/disconnect seam; default does no network
  probe or browser launch. `client.activity` validates the report shape and returns
  `{}` without storing presence (capability remains `client_activity: false`).

## Slice 3 bounded implementation notes

- **Canonical session extras** (`crates/rpc/src/session_ops.rs`, `session_export.rs`):
  `session.info` projects the canonical inventory (source/provider/model/lazy/profile
  identity/cwd/title/archived/times/reasoning/tools/skills/MCP status/version/branch/
  enabled toolsets/tool count); project refs, release dates, update notices, prompt-cache
  clock and credential hints remain simplified/empty. `session.transcript` pages durable
  active rows over the compression lineage (`limit` 1..500, oldest/latest order, bound
  cursor to session/child/order, 2 MiB page shaping, live-seed fallback, subagent child
  availability/running from the registry or persisted status records); compaction handoff
  rows are not re-inserted, `reset` is always false, cursor durability is offset-based
  per process, and tool rows keep bounded context/args rather than upstream's full
  display projection. `session.context_breakdown` uses the shared local context
  estimator without live-agent `context_files` or prompt-cache window; `session.account_usage`
  returns empty plan lines and `nous_route` without portal usage bars. `session.export`/
  `session.save` share `hermes_tools::session_export` with CLI `/save` (JSON/Markdown/HTML,
  redaction, 16 MiB cap, atomic no-clobber save under `<profile>/sessions/saved`).
  `session.prune` maps the supported `DashboardPruneQuery` filters and never-active empty
  session deletion; `lineage_tips_only` is rejected as unsupported, live-session retirement
  and routing/media cleanup are not performed. `session.detach` removes only the matching
  connection subscription (no idle row completion/orphan-close timer); stale/foreign
  subscription ids answer `detached:false`. `session.automation` runs the persisted
  goal/loop/heartbeat managers (`evaluate_after_turn` and `command` fail closed in the
  result `error` field; viewer-driven ownership fencing is absent). `terminal.resize` stores
  per-session `cols`. `rollback.session_diff` wraps `CheckpointManager.session_diff` with a
  4 MiB line-bounded body. `clarify.respond` resolves an open clarify request by id for
  the session (empty answer skipped); execution generation is type-checked but not fenced.
  `command.observe` validates recognized built-ins/extra command names, skips running-turn
  escape hatches, and fires `pre_command` in the session's profile (awaited in-process;
  plugin/skill command discovery is bounded).
- **Activity** (`crates/rpc/src/reactions.rs`, `insights.rs`): `message.react` stores
  Tapback-style reactions through `hermes_sqlite::set_message_reaction` (row id or newest
  role, clear/retract, author checks, upstream error codes). `insights.get` summarizes
  `hermes_sqlite::insights_report` over the last `days` (0..3650).
- **Profiles** (`crates/rpc/src/profiles_admin.rs`): `profiles.create` creates profiles
  through `hermes_config::Profiles::create_with` (clone/source resolution, raw config refs
  preserved, best-effort env/auth mirroring, model pin, optional receipt; alias creation
  and full provision receipt parity are simplified). `profiles.describe` lists soul,
  model pin, installed skills, configurable toolsets and MCP server enable/transport state.
  `profiles.configure` applies independent sections: `ui_meta` merge with 64 KiB cap and
  per-key CAS revisions in `profile.yaml`, SOUL/description/model pin, toolsets pin
  (`platform_toolsets.cli`), disabled skills and MCP toggles copying missing launch servers
  verbatim; `--ignore-user-config` refuses with `5064`. The model-selection guard
  (`confirm_expensive_model`/`confirm_required`) is not ported and `profile.yaml` writes
  normalize YAML formatting.
- **Tools/config/CLI** (`crates/rpc/src/tools_ops.rs`, `cli_ops.rs`, `side_agent.rs`,
  `shell.rs`, `backend.rs`): `tools.show` groups the enabled port registry tool definitions
  by toolset (workspace-gated tools use the session/default cwd; deferred `tool_search`,
  MCP and plugin definitions are absent). `tools.configure` persists toolset pins and
  `mcp_servers.<server>.tools.exclude` edits and reports `changed`/`unknown`/
  `missing_servers`/`reset`/`info`; it does not rebuild a resident agent. `reload.env`
  re-reads the profile `.env` into a per-server snapshot and reports changed keys without
  mutating the process environment. `reload.mcp` honours the confirmation gate (persisting
  the `always` opt-out), hashes the raw `mcp_servers` config as `loaded_rev`, reports
  cached enabled/connected/unavailable servers and updates a live idle session's
  `session.info` (no real MCP shutdown/rediscovery or coalescing). `llm.oneshot` renders
  the `commit_message` template or accepts explicit instructions/input through the
  injectable `SideAgentRunner`/`AuxiliaryTaskClient` seam (temperature/max_tokens/model
  override are not forwarded). `cli.exec` refuses interactive argv shapes, runs an
  injectable `CliExecutor` seam (local default resolves `HERMES_CLI_BIN`/`hermes` on PATH
  with scrubbed env, bounded timeout, trimmed output cap). `agents.list` projects
  `TurnRunner::process_summary` (implemented by `ProfileBackend` from its process registry).
- **Free tier** (`crates/rpc/src/free_tier.rs`): guest identity state lives in the profile
  `auth.json` `providers.nous` block (`is_guest_state`), sign-in offer schedules in
  `<profile>/free_tier/*.json`; provisioning/challenges route through the injectable
  `FreeTierBackend` seam (default fails closed with no network). Status/ack/claim/challenge
  validation and the local `billing.state` guest override are wired; install-wide offer
  roots (vs per-profile), persistent mint-failure memo/cooldown, shared-root guest state
  fallback and real portal minting are not ported.
- **Shared metrics** (`crates/rpc/src/shared_metrics.rs`): raw `config.yaml`
  `telemetry.shared_metrics.{enabled,send,offer_version}` consent with `{enabled,send,
  decided,reask}` (`OFFER_VERSION=2`), opt-out purging of onboarding/pending receivables,
  first-run setup event, fire-and-forget reports through an injectable
  `SharedMetricsBackend` (default no-op), onboarding latch files and desktop daily/
  long-frame day latches under `<profile>/telemetry/shared_metrics/`, per-day caps and
  startup launch-id dedup. No uploader or SQLite consent-window store is ported; vocabulary
  bucketing is bounded rather than upstream's full closed sets.
- **Host/diagnostics** (`crates/rpc/src/host.rs`, `diagnostics.rs`): `system.battery` runs
  an injectable `BatteryBackend` (local `pmset`/sysfs probe, fail-open category); host
  battery scripts/types are absent. `diagnostics.share_nous` builds a force-redacted
  bundle (`summary.txt`, bounded `error-context.txt`, up to four sanitized `client/*`
  files) and wraps an injectable `DiagnosticsBackend` upload seam, always returning a
  structured `{ok,...}` envelope (default fails closed with no network; no gzip/envelope
  packaging or log collection beyond the supplied context/files).
- **Delegation/handoff** (`crates/rpc/src/delegation_handoff.rs`, `crates/sqlite/src/lib.rs`):
  `delegation.status` reports all live registry children plus parsed delegation limits;
  `delegation.pause` toggles the process-local spawn-pause flag (spawn admission itself
  still does not consult the flag). `handoff.request` validates a live idle session and a
  locally configured/enabled platform home (no relay-fronted/platform-plugin resolution),
  then writes durable `session_metadata.handoff_*` rows; `handoff.state` reads them and
  `handoff.fail` compare-and-swaps only `pending -> failed` with a 500-char error bound.
  No watcher claims/runs/completes handoffs.
- **Image** (`crates/rpc/src/image.rs`): `image.generate` probes/runs an injectable
  `ImageBackend` sealing onto `hermes_tools::image_generate::ImageGenerate`; local/data-URL
  results become `image_data` within the cap (remote provider URLs are not downloaded;
  backend failures map to `5071`). `image.render` honours `display.inline_images` and the
  client terminal pick (`unicode` half-block cells or `kitty` virtual placements with
  stable hashed ids, chunked APC transmits and placeholder rows), clamping previews to
  64×16 cells; only local PNG/BMP are decoded by the built-in codec (JPEG/WebP/TIFF/GIF
  render as `off`), and iTerm icons/placements are not emitted.

## Slice 4 bounded implementation notes

- **Learning** (`crates/tools/src/learning.rs`, shared with the dashboard
  `/api/learning/*` routes; `crates/rpc/src/learning.rs`): `learning.frames` renders the
  upstream timeline frames/legend/categories/buckets/summary/axis play-through from the local
  profile learning graph (learned skills from `skills/.usage.json` + `MEMORY.md`/`USER.md`
  cards), with upstream default/clamp behavior (`cols`>=20, `rows`>=10, `frames` 2..240).
  `learning.detail`/`edit`/`delete` reuse the shared node mutation helpers: memory edits/deletes
  go through the locked `MemoryStore` mutation path; skill edits go through
  `SkillManage::apply_user`; skill deletes respect pins and archive through
  `skill_usage::archive_skill` (restorable). Mutations return `{ok, message}` instead of RPC
  errors; base bundled skills and external mounts are not treated as learned, and prompt cache
  invalidation is process-local/bounded.
- **Inbox** (`crates/rpc/src/inbox.rs`, `crates/sqlite/src/cron_inbox.rs`): `inbox.list` reads
  live `cron_inbox`-marked rows from the profile session store (newest 200 window sorted by
  delivery time, `limit` 1..200, `unread_count` over that window, `running` derived from
  `ended_at`/continued marker); `inbox.read` marks one item's shared `last_read_at` watermark
  read/unread across its compression lineage, refusing non-items as canonical `not_found`.
  `files=0`/continued watermark details are simplified to the local store's marker semantics.
- **Prompt admission controls** (`crates/rpc/src/admissions.rs`,
  `crates/sqlite/src/prompt_admissions.rs`): durable `rpc_prompt_admissions` ledger stores
  request/admission ids, payload digest, `queued`/`started`/`unknown`/`terminal` status,
  outcome, owner process instance, execution generation and terminal result/usage.
  `prompt.submit` keeps the legacy `{"status":"streaming"|"queued"}` shape when no request id
  is supplied; supplying `submission_id`/`input_id` also names the admission and adds
  `admission_id` to that reply. Snapshot `inflight`/`queued` and `message.complete` expose the
  admission id. `prompt.receipt` returns upstream `AdmissionStatus` (with optional terminal
  `result`/`usage` for `include_result`); a `started` row owned by another server instance is
  normalized to `unknown` on read. `prompt.cancel` retires queued rows and interrupts a
  matching started live turn (settling `interrupted` in the call); `prompt.resolve_unknown`
  acknowledges an `unknown` generation as terminal `interrupted` (replay-safe);
  `prompt.steer_queued` transfers a queued prompt into the running turn's steer queue
  (`started` read while transferring, settling `steered` on completion or `interrupted` on
  failure); `prompt.replace_queued` cancels the old queued row and admits the edited prompt at
  the FIFO tail in one SQLite transaction with bound exact retry. Bounded gaps: repeated
  `steering` transfers settle with the receiving turn instead of requeuing unconsumed text;
  queued rows are not automatically drained after a full process restart; no per-capability
  actor permissions; authority epoch stays the server's single epoch (generation + owner
  instance fence restarts); queue cap matches the live queue's 16-slot bound for actual
  execution.
- **Pets** (`crates/rpc/src/pets.rs`): local `<profile>/pets/<slug>/` store with `pet.json` +
  spritesheet, `display.pet.*` config writes, `pet.info`/`info.meta` send-once revision,
  `pet.gallery` installed-only/offline + injectable manifest rows, `pet.select`/`remove`/
  `rename` (dir/thumb/config follow), `pet.export` as a stored-entry `.zip` base64,
  `pet.thumb` cached PNG data URI, `pet.disable`/`scale` (clamped 0.1..3.0),
  `pet.cells` Unicode half-block cell frames and kitty virtual placements, plus
  `pet.cancel`/`generate.status`/`generate`/`hatch` staged under
  `<profile>/cache/pet-gen/<token>/`. `PetBackend` is injectable for petdex manifest/install/
  remote thumbnail fetch and generation/hatch; the default fails closed without network or an
  image provider (`generate.status` false/empty, generate/hatch/install `5031`,
  gallery installed-only, thumb local-only). Sheets decode with the built-in PNG/BMP codec
  only (WebP pets still ship bytes/metadata but render no frames/thumbnails), reference/generated
  images are PNG data URLs, generation progress streams init/draft events, hatch installs
  without activating, and remote URLs are restricted to `petdex.dev` hosts before reaching the
  seam.
- **Workers** (`crates/rpc/src/workers.rs`, `crates/sqlite/src/worker_executions.rs`):
  durable `rpc_worker_executions`/`rpc_worker_receipts` ledger for `worker.register` (compute
  only, idle session if prompt admissions/workers are active), `worker.adopt` and
  `worker.persist`. The producer claim binds profile/session/execution/generation/pid/birth/
  secret, checks a live-process proof through the injectable `WorkerProcessProbe` seam
  (default local pid liveness + start-time fingerprint) and stores a hashed claim digest.
  Persistence receipts are sequence-fenced and digest-idempotent in one transaction; the
  bounded operation subset is `execution.finish`, `transcript.append`, `session.title`,
  `session.activity`, `session.end`, `session.lifecycle`, `usage.main` and `usage.auxiliary`;
  other upstream operations (`child.reserve`, `delegation.*`, lease/compression/sidecar ops)
  fail closed as `invalid_params`. The legacy RPC transport has one local trust domain, so
  worker-adoption capability tickets are not modeled.
- **Queue producers** (`crates/rpc/src/producers.rs`): `a2a.forward` validates the exact
  identity tuple, maps it deterministically to a profile session in
  `state_meta` (`a2a.session.<hash>`, next generation after a deleted row), resumes/seeds the
  session and admits `input_id` through the ordinary prompt ledger, returning
  `AdmissionStatus` + `session_id` + stored `result`. `kanban.run` validates the board slug,
  reads the profile/override `kanban.db` claim (`running` task + matching current run/lock),
  refuses stale/mismatched claims, appends the durable `owner_admitted` marker, ensures a
  deterministic producer session and admits a queued card prompt returning
  `{session_id, receipt}`. Bounded gaps: no native-owner ticket authorization (local RPC trust
  domain), no finite-card marker/worker process reservation, no cross-profile handoff, and the
  kanban worker context/env binding is not injected into a host turn.
- **Preview restart** (`preview.restart` in `crates/rpc/src/server.rs`): validates a live
  session and required URL (`4012`), validates/forwards cwd/context into the upstream restart
  prompt rules, emits `preview.restart.progress`/`preview.restart.complete` with a `preview_*`
  task id and runs through the injectable `SideAgentRunner` seam (default auxiliary one-shot).
  It does not spawn a full hidden tool-using agent, set a per-task terminal cwd override, or
  stream per-tool progress.

## Remaining method-surface status

All 294 contract-listed upstream method names are now registered (no unported `-32601`
rows). The former unported groups — learning/inbox/queue producers, prompt admission
controls, pets/preview extras and workers — are implemented with the bounded seams and gaps
documented in "Slice 4 bounded implementation notes" above. Behavioral gaps within
implemented methods remain listed in the sections above.
