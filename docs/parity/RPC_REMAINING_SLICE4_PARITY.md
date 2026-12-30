# RPC remaining methods — slice 4 parity notes

Upstream reference: pinned `tui_gateway/` + `gateway/` + `agent/` at `403e2102`
(`methods_tools.py`, `methods_session.py`, `methods_prompt.py`, `contracts/canonical.py`,
`contracts/canonical_sessions.py`, `contracts/tools_mcp_plugins.py`,
`contracts/projects_pets.py`, `contracts/billing_delegation_pets.py`,
`contracts/prompt_voice.py`, `gateway/session_inbox.py`, `gateway/session_queued_controls.py`,
`gateway/session_worker*.py`, `gateway/session_a2a.py`, `gateway/session_kanban.py`,
`agent/learning_graph.py`, `agent/learning_graph_render.py`, `agent/learning_mutations.py`,
`agent/pet/*` and `persistence/sqlite/{conversation,workers,authority}`).

This slice adds the last 32 contract-listed RPC method names (294 of 294 total now
implemented, zero unported `-32601` rows) while preserving existing wire envelopes, error
codes, replay, server-request and transport behavior. Local state is durable in the profile
SQLite store or filesystem; network/image-provider/process/side-agent behavior sits behind
injectable seams with fail-closed defaults. No `PORT_SPEC` edits.

## Implemented methods

- **Learning** (`crates/rpc/src/learning.rs`, shared `crates/tools/src/learning.rs` moved out
  of the dashboard portal-admin helpers): `learning.frames`, `learning.detail`,
  `learning.delete`, `learning.edit`. The journey graph/timeline renderer is shared with the
  dashboard `/api/learning/*` routes; memory edits/deletes use the locked memory store, skill
  edits use `SkillManage::apply_user`, and skill deletes archive via
  `skill_usage::archive_skill` with pin protection.
- **Inbox** (`crates/rpc/src/inbox.rs`, `crates/sqlite/src/cron_inbox.rs`): `inbox.list`,
  `inbox.read` over live `cron_inbox` marker rows, shared `last_read_at` watermark across the
  compression lineage, `limit` 1..200, delivered-time ordering and unread counts.
- **Prompt admission controls** (`crates/rpc/src/admissions.rs`,
  `crates/sqlite/src/prompt_admissions.rs`, `prompt.submit` integration in
  `crates/rpc/src/server.rs`): `prompt.receipt`, `prompt.cancel`,
  `prompt.resolve_unknown`, `prompt.steer_queued`, `prompt.replace_queued`.
  - Durable `rpc_prompt_admissions` ledger with request identity/payload digest, status,
    outcome, owner process instance, generation and terminal result/usage.
  - Legacy `prompt.submit` response shapes (`{"status":"streaming"}` / `{"status":"queued"}`)
    are preserved; callers passing `submission_id`/`input_id` can address the admission by
    that id and receive it in the reply. Resume snapshots (`inflight`/`queued`) and
    `message.complete` expose the admission id.
  - A `started` row owned by another server instance normalizes to `unknown`; explicit
    `prompt.resolve_unknown` acknowledges it as terminal `interrupted` without replay.
  - Queued steer transfers move the prompt into the running turn's steer queue and settle
    `steered` on turn completion (or `interrupted` on failure/cancel); replacements cancel the
    old queued admission and admit the edited prompt at the FIFO tail in one SQLite
    transaction with bound exact retries.
- **Pets** (`crates/rpc/src/pets.rs`): `pet.cancel`, `pet.cells`, `pet.disable`, `pet.export`,
  `pet.gallery`, `pet.generate`, `pet.generate.status`, `pet.hatch`, `pet.info`,
  `pet.info.meta`, `pet.remove`, `pet.rename`, `pet.scale`, `pet.select`, `pet.thumb`.
  - Local `<profile>/pets/<slug>/` store, `display.pet.*` config, revision send-once info
    payload, cached PNG thumbnails, stored-entry `.zip` export, rename/remove config follow-up.
  - Pure-Rust Unicode half-block cell frames and kitty virtual placements; global
    `pet.generate.progress` / `pet.hatch.progress` events.
  - Injectable `PetBackend` seam for petdex manifest/install/remote thumbnail source and
    generation/hatching; default fails closed (`generate.status` false/empty, install/generate/
    hatch `5031`, gallery installed-only, thumb local-only).
- **Workers** (`crates/rpc/src/workers.rs`, `crates/sqlite/src/worker_executions.rs`):
  `worker.register`, `worker.adopt`, `worker.persist`.
  - Durable `rpc_worker_executions` / `rpc_worker_receipts`; producer claim binds
    profile/session/execution/generation/pid/birth/secret and checks live process proof via
    the injectable `WorkerProcessProbe` seam (default local pid liveness + start-time
    fingerprint).
  - Sequence-fenced, digest-idempotent receipt transaction; bounded operations
    `execution.finish`, `transcript.append`, `session.title`, `session.activity`,
    `session.end`, `session.lifecycle`, `usage.main`, `usage.auxiliary`; other operations fail
    closed as `invalid_params`.
- **Queue producers** (`crates/rpc/src/producers.rs`): `a2a.forward`, `kanban.run`.
  - `a2a.forward` maps identity tuples deterministically in `state_meta`, recreates on the
    next generation after deletion, seeds/resumes the session and returns the admission
    status plus `session_id` and stored result.
  - `kanban.run` validates the profile/override kanban DB claim (running task/current
    run/lock), refuses stale/mismatched claims, records the durable `owner_admitted` event,
    ensures the deterministic producer session and admits the card prompt.
- **Preview restart** (`preview.restart` in `crates/rpc/src/server.rs`): validates a live
  session and URL (`4012 url required`), ports the upstream restart prompt rules, and runs an
  injectable `SideAgentRunner` task with `preview.restart.progress`/`complete` events and a
  `preview_*` task id.

## Shared changes

- `crates/tools/src/learning.rs` (+ `lib.rs`): shared journey graph, timeline renderer and
  node mutations extracted from dashboard `portal_admin.rs`; the dashboard handlers now call
  the shared module under the existing state write lock.
- `crates/sqlite/src/{prompt_admissions,worker_executions}.rs` (+ `lib.rs`): durable tables
  and helpers; `cron_inbox.rs` gained Inbox list/read helpers; `kanban.rs` gained
  `append_task_event`.
- `crates/rpc/src/server.rs`: pet/worker seam fields and builders, dispatch arms, contract
  key sets, prompt admission ledger integration in `prompt.submit`/queue drain/turn
  completion/interrupt/close, snapshot admission projection, producer session helper and
  `preview.restart`.
- `crates/rpc/src/lib.rs`: module declarations and public seam exports.
- No `PORT_SPEC` edits.

## Verification

- `crates/rpc/tests/slice4_local_stores.rs`: learning frames/detail/edit/delete, Inbox
  list/read, pet local store/info/cells/gallery/thumb/export/rename/scale/remove, prompt
  receipt/cancel/steer/replace/restart-unknown/resolve/include_result, a2a and kanban
  producers.
- `crates/rpc/tests/slice4_runtime_seams.rs`: fake `PetBackend` gallery/install/generate/
  hatch/thumb plus default fail-closed behavior, fake `WorkerProcessProbe` register/adopt/
  persist receipts and refusals, and `preview.restart` side-agent progress/completion.
- Workspace fmt/clippy and `cargo test --locked -p hermes-rpc` plus existing suites stay
  green.

## Known bounded gaps

See `crates/rpc/GAPS.md` ("Slice 4 bounded implementation notes"). Highlights: pet
generation/hatching requires an injected provider seam and sheets decode PNG/BMP only; worker
persistence supports a bounded operation subset without capability tickets/delegation ops;
steer transfers settle with the receiving turn instead of requeuing unconsumed text and
queued admissions do not auto-drain after a full restart; kanban/a2a run in the local trust
domain without native-owner tickets or cross-profile handoff; `preview.restart` runs through
the side-agent seam rather than a hidden tool-using agent.
