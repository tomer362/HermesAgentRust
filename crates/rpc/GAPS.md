# hermes-rpc parity notes and explicit gaps

Upstream source: `tui_gateway/` at pinned `403e21026342e4fb5856fee10926213e10b9e678`,
primarily `transport.py`, `ws.py`, `rpc_dispatch.py`, `server.py`,
`methods_session.py`, `methods_session_interrupt.py`, `methods_prompt.py`,
`event_replay.py`, `contracts/registry.py`, `contracts/liveness.py`,
`contracts/events.py` and `contracts/sessions.py`.
See `docs/parity/RPC_EXTENDED_METHODS_PARITY.md` for the extended-method slice notes.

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
  auto_resume_recent subset), `config.show`, `profiles.list`, `model.options`, `tools.list`,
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
  294 contract-declared method names (the generated `rpc_methods.tsv` only
  captures 148 static `@method(...)` decorators). This crate implements 108 of
  those upstream names plus port extensions (`gateway.ping`, `session.fork`,
  `session.mutate`, `session.stats`, `subagent.continue`, `mcp.interactive.*`,
  `groups.authority.claim`, `groups.driver`). The remaining 186 contract-listed
  names are listed below; inventory row statuses are tracked in
  `PORT_SPEC/inventory/rpc_methods.tsv`.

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
  missing-row `4007` match upstream, and `on_session_delete` hooks fire. `session.close` returns upstream's
  `{closed, messages}` shape and invokes plugin `on_session_finalize` hooks
  (plus `on_session_end` when the session was running) through the shared
  `ProfileHookRuntime`/shell-hook path (result string/`message` fields become
  `messages`); automatic reap/disconnect paths and memory commit remain
  outside this hook.
- `session.status` renders a richer bounded summary (session/title/model/
  provider/reasoning/cwd/branch/messages/status/created/last activity/tokens/
  cache/api calls/total/cost/context/compressions/configured MCP servers);
  upstream's full rendered `/status` (egress, project info, billing, host
  details, goals/loops sections) is not ported. `config.show`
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

## Unported upstream methods (answer `-32601`)

Inventory rows not registered by this crate (the generated TSV has 148
static-decorator rows; the list below also includes methods declared through
dynamic handlers/contracts in pinned upstream: 190 contract-listed names in
total):

- **Billing / subscription / free tier**: `billing.auto_reload`,
  `billing.charge`, `billing.charge_status`, `billing.keep_going_on_credits`,
  `billing.state`, `billing.step_up`, `free_tier.ack_notice`,
  `free_tier.challenge_result`, `free_tier.claim_nudge`, `free_tier.provision`,
  `free_tier.status`, `subscription.change`, `subscription.preview`,
  `subscription.resume`, `subscription.state`, `subscription.upgrade`,
  `usage.bars`.
- **Connectors / hosted tools**: `connectors.accounts`,
  `connectors.accounts.remove`, `connectors.accounts.rename`,
  `connectors.catalog`, `connectors.connect`, `connectors.list`,
  `connectors.operation.status`, `connectors.operation.wake`,
  `connectors.policy.get`, `connectors.policy.set`, `connectors.tools`,
  `connection.respond`.
- **Display / desktop / pets / system**: `display.install`,
  `display.lease.acquire`, `display.lease.release`, `display.observe`,
  `display.start`, `display.status`, `display.stop`,
  `display.switchSandboxImage`, `display.thumbnail`, `pet.cancel`, `pet.cells`,
  `pet.disable`, `pet.export`, `pet.gallery`, `pet.generate`,
  `pet.generate.status`, `pet.hatch`, `pet.info`, `pet.info.meta`,
  `pet.remove`, `pet.rename`, `pet.scale`, `pet.select`, `pet.thumb`,
  `preview.restart`, `system.battery`, `diagnostics.share_nous`,
  `shared_metrics.desktop_daily`, `shared_metrics.desktop_dislike`,
  `shared_metrics.desktop_feature_use`, `shared_metrics.desktop_friction`,
  `shared_metrics.desktop_long_frames`, `shared_metrics.desktop_onboarding`,
  `shared_metrics.set`, `shared_metrics.slash_command`,
  `shared_metrics.startup_latency`, `shared_metrics.status`,
  `shared_metrics.update_run`, `i18n.catalog`, `i18n.languages`.
- **Attachments / media / input**: `file.attach`, `image.attach`,
  `image.attach_bytes`, `image.detach`, `image.generate`, `image.render`,
  `clipboard.paste`, `input.detect_drop`, `pdf.attach`,
  `terminal.resize`, `voice.record`, `voice.toggle`, `voice.tts`,
  `wake.feed`, `wake.pause`, `wake.resume`, `wake.start`, `wake.status`,
  `wake.stop`.
- **Voice / browser / shell / CLI**: `browser.manage`, `cli.exec`, `shell.exec`,
  `client.activity`, `llm.oneshot`, `reload.env`, `reload.mcp`,
  `tools.configure`, `tools.show`, `command.observe`, `process.kill`, `process.list`,
  `process.stop`, `runtime.describe`.
- **Sessions / prompts / handoff / projects / onboarding**:
  `session.account_usage`, `session.automation`,
  `session.context_breakdown`, `session.detach`, `session.export`,
  `session.info`, `session.prune`, `session.save`,
  `session.transcript`, `prompt.cancel`,
  `prompt.receipt`, `prompt.replace_queued`, `prompt.resolve_unknown`,
  `prompt.steer_queued`, `clarify.respond`, `rollback.session_diff`, `delegation.pause`,
  `delegation.status`, `handoff.fail`, `handoff.request`, `handoff.state`,
  `projects.add_folder`, `projects.archive`, `projects.create`,
  `projects.delete`, `projects.discover_repos`, `projects.for_cwd`,
  `projects.get`, `projects.list`, `projects.project_sessions`,
  `projects.record_repos`, `projects.remove_folder`, `projects.set_active`,
  `projects.set_primary`, `projects.tree`, `projects.update`,
  `onboarding.set_run`, `onboarding.skip`, `onboarding.start`,
  `onboarding.state`, `insights.get`, `learning.delete`, `learning.detail`,
  `learning.edit`, `learning.frames`, `message.react`, `agents.list`,
  `cron.cancel`, `cron.manage`, `cron.recover`, `cron.status`, `cron.submit`,
  `kanban.run`, `inbox.list`, `inbox.read`, `a2a.forward`.
- **Profiles / plugins / groups workers**: `profiles.configure`,
  `profiles.create`, `profiles.describe`, `profiles.get_asset`,
  `profiles.set_asset`, `plugins.catalog.lookup`, `plugins.list`,
  `plugins.manage`, `model.disconnect`, `model.save_key`, `worker.adopt`,
  `worker.persist`, `worker.register`.
