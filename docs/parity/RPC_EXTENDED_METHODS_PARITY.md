# Extended RPC methods — parity notes

Upstream reference: pinned `tui_gateway/` at `403e2102` (`methods_session_foreign.py`,
`methods_session.py`, `session_compression.py`, `session_lifecycle.py`,
`session_auto_continue.py`, `methods_prompt.py`, `methods_complete.py`,
`methods_slash.py`, `methods_config.py`, `methods_config_set.py`,
`change_watcher.py`, `methods_machine.py`, `contracts/`).

This slice fills documented `hermes-rpc` gaps with bounded, deterministic ports;
it preserves existing method envelopes, error codes, replay/auth/transport behavior
and adds loopback/in-process tempdir coverage in `crates/rpc/tests/extended_methods.rs`.

## New methods / extensions

- `session.foreign.list` / `preview` / `import` — shared parser/discovery in
  `crates/sqlite/src/foreign_sessions.rs` (also used by `hermes sessions import`),
  retained-path hashed handles (64 hex), newest-first pages (limit 1..=50),
  last-40/8k preview, `already_imported`, idempotent import with `origin_json`
  provenance (`hermes_sqlite::SeedSession` now carries `origin_json`/`profile_name`).
  In-process concurrent imports are serialized; cross-process imports rely on a
  re-check without a DB unique constraint.
- `spawn_tree.save` / `list` / `load` — per-session snapshot dirs, UTC timestamp
  filenames, `_index.jsonl` cache with legacy directory scan fallback, 32 MiB
  load cap and spawn-trees-root confinement (code `4030` outside root).
- `project.facts` / `verification.status` — extend `ProjectFacts` in
  `crates/sqlite/src/verification_evidence.rs` with manifests/package managers/
  context files and expose `verification_status` over profile SQLite evidence.
- `machine.facts`, `setup.status`, `setup.runtime_check` — read-only host/config/
  env/auth-store/pool/custom-provider probes; named profiles resolve through
  `Profiles::show_details`; `setup.runtime_check` reports strict missing-credential
  and unknown-provider failures as results (`ok: false`), never network calls.
- `paste.collapse` — spills composer text under `<profile>/pastes/` and returns
  the numbered placeholder/path/line count.
- `prompt.btw` / `prompt.background` — injectable `SideAgentRunner` seam
  (`crates/rpc/src/side_agent.rs`; default `AuxiliaryTaskClient` one-shot),
  emits `btw.complete` / `background.complete` after the RPC response.
- `session.compress` + `/compress` — shared manual-compression core moved to
  `crates/runtime/src/manual_compress.rs` (CLI and RPC both use it);
  `ProfileBackend` summarizes through the profile model/auxiliary route,
  persists `compaction_guards` + `compactions`, updates live messages and emits
  `session.info`.
- `session.create` seed `messages` / `parent_session_id` — user/assistant seeds
  persist immediately (`seed_session`); branch title derives from parent title;
  system seed rows and `display_kind: hidden` are documented gaps.
- `session.resume` — projects live `inflight` (`user`, `assistant`, `streaming`)
  and `queued` (`user`), plus `auto_continue: null`.
- `session.close` — returns plugin `on_session_finalize` messages (and fires
  `on_session_end` for a running close) through the merged `ProfileHookRuntime`
  / `TurnRunner::invoke_hook` path; inflight state is cleared before teardown.
- `session.status` — richer bounded render (created/last activity/cache/api
  calls/cost/context/compressions/configured MCP servers).
- `commands.catalog` skill execution — `slash.exec` / `command.dispatch` expand
  a profile skill into `{"type":"send"}` with the skill body and instruction.
- `gateway.ready` skin + `config.get`/`set` `skin` + `skin.changed` broadcast —
  resolved payload from `display.skin` and `<profile>/skins/<name>.yaml`.

## Remaining gaps

- `clipboard.paste`, image/file attachments, `plugins.catalog.lookup`, and the
  other methods listed in `crates/rpc/GAPS.md` were ported in the follow-up slice;
  see `docs/parity/RPC_REMAINING_SLICE2_PARITY.md` and the updated `crates/rpc/GAPS.md`.
- Vault RPC methods are not duplicated here: the merged `dev/port` slice already
  provides `crates/rpc/src/vault.rs` and `crates/rpc/tests/vault_rpc.rs` (see
  `crates/rpc/GAPS.md` and `docs/parity/SECRETS_VAULT_PARITY.md`).
- No cross-process compression lock, session-key rotation/lineage on compress,
  post-compress system-prompt rebuild, failed-turn `inflight` retention,
  crash `auto_continue` markers, plugin finalize on reap/disconnect, skin file
  watcher (`skin.changed` only on RPC config writes), live agent `/btw` fork,
  or stacked skills/bundles.
- `tools.list` still reports only registry toolsets (no discovered MCP/plugin
  tools); `groups.approve` resolves a live exact-coordinate waiter and fails closed only when the
  request no longer matches a pending hosted-room approval (see `crates/rpc/GAPS.md`).
