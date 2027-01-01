# Filesystem checkpoints and `/rollback` parity notes

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678`. This slice extends the existing
`hermes checkpoints` maintenance commands with the checkpoint manager, `/rollback`,
undo hints and profile-rename rekeying from `agent/checkpoints/{manager,refs,pruning,undo_hint,manager_profile_rename}.py`
and the CLI/gateway/RPC call sites.

## Implemented

### Shared git-backed checkpoint manager (`crates/tools/src/checkpoints/`)

- `manager.rs` (`CheckpointManager`) keeps the upstream single bare store layout under
  `<profile>/checkpoints/store`: `refs/hermes/<hash16>`, `projects/<hash16>.json`
  (with parent `(dev, ino)` volume evidence on Unix), `indexes/<hash16>`,
  `ledgers/<hash16>.json`, shared `info/exclude`, `.<base>.lock` cross-process lock and
  `.gc-pending` marker. It is injectable with an explicit base/profile, settings
  (`CheckpointSettings::from_source` accepts the config mapping and legacy boolean
  `checkpoints: true|false`) and an injectable `Clock` (`FakeClock` in tests); the git
  binary is overridable via `HERMES_CHECKPOINT_GIT`.
- Git is isolated from the host config (`GIT_CONFIG_GLOBAL/SYSTEM=/dev/null`,
  `GIT_CONFIG_NOSYSTEM=1`) and redirected with `GIT_DIR`/`GIT_WORK_TREE`/per-project
  `GIT_INDEX_FILE`; the user's project `.git` is never touched. Store self-exclusion
  pathspecs keep the checkpoint base and lock out when the workdir contains the store.
- Snapshots honor `DEFAULT_EXCLUDES` (dependencies, build output, caches, venvs, VCS,
  compiled binaries, media, secrets, OS junk, logs, Hermes browser profiles) and
  `max_file_size_mb` (pre-stage oversize pathspec preflight + post-stage index cleanup),
  skip >50k-file trees, dedup once per turn, take one pre-rollback snapshot before a
  restore, and enforce `max_snapshots` / `max_total_size_mb` via the take-path
  `Pruner` (ref rewrite + deferred `.gc-pending`, same commit identities as maintenance).
- Each checkpoint commit body records `Hermes-Taken-At: <unix.fraction>`; per-session/turn
  metadata is recorded under `refs/hermes-meta/<project-hash>/<session-hash>/<turn>` as a
  small metadata commit (`metadata.json`: session, turn, checkpoint hash, workdir, reason,
  take time, nested repositories). `hermes checkpoints prune` deletes these refs with the
  pruned project so GC can reclaim them.
- Safe restores use the agent-write ledger: whole-tree restores preserve files the user
  hand-edited after Hermes' last write (`skipped_user_edits`), keep oversize files that
  have no stored copy (`skipped_oversize`), report failed deletes, and leave Hermes-created
  files absent from the checkpoint deleted. A missing/empty ledger falls back to a full
  restore. Single-file restores validate relative paths/NT namespaces and nested gitlinks.
- `undo_hint.rs` implements `checkpoint_taken_at` (exact body trailer or author second),
  read-only `undo_changed_files` (snapshot base tree + name-only diff/ls-files through a
  throwaway index), `undo_span_start`, `format_undo_rollback_hint`, and
  `rollback_rewinds_newest_turn` ambiguity rules.
- `profile_rename.rs` rekeys profile-local projects after `hermes profile rename`: moves
  the project ref, metadata, rebased agent-write ledger, metadata refs and drops the old
  index; retries keep checkpoints taken under the new name.

### Pre-tool/turn hooks (`crates/tools/src/dispatcher.rs`)

- `Tools::with_checkpoint_manager` attaches a manager; `Tools::begin_turn` resets
  per-turn dedup and advances the session/turn metadata counter. In `invoke_internal`,
  `write_file`, `patch` and destructive `terminal` commands (upstream heuristic) take a
  snapshot before running; successful `write_file`/`patch` results record the written
  paths in the agent-write ledger. Existing workspace write guards and tool preflights are
  unchanged.
- Wired into CLI chat (interactive and one-shot), the RPC `ProfileBackend`, and gateway
  API turns (`prepare_gateway_turn_with_surfaces`), each calling `begin_turn` per turn.

### `/rollback` surfaces

- CLI interactive (`crates/cli/src/interactive.rs`): `/rollback` lists current-project
  checkpoints (falling back to the cross-project "all directories" view), `/rollback diff
  <N|hash>` previews up to 80 lines, `/rollback <N|hash> [<file>] [--all]` restores with
  safe hand-edit preservation by default, reports kept/oversize/failed paths and the
  automatic pre-rollback snapshot, and undoes the newest chat turn when it made or followed
  the checkpoint. `/undo` prints the changed-files rollback hint. Added to `/help`.
- RPC (`crates/rpc/src/{commands,server}.rs`): `rollback.list` (with optional
  `undo_since` hint), `rollback.diff`, `rollback.restore` (safe unless `all: true`;
  rejects non-boolean `all`; rewinds newest chat turn and reports `history_removed`),
  `/rollback` slash command, and `/undo`/`session.undo` undo-hint fields.
- Messaging gateway router (`crates/gateway/src/router.rs`): `/rollback [diff] <N> [--all]`
  replies with list/diff/restore results using the profile's store.
- SQLite `write_messages`/`seed_session` now stamp message rows with the append time so
  undo hints can bound the undone span without sleeps.

### Maintenance compatibility

`crates/cli/src/checkpoints_cmd.rs` is preserved (status/prune/clear/clear-legacy), and
its prune now also deletes `refs/hermes-meta/<hash>/*` when it deletes an orphan/stale
project ref. Its lock, `.gc-pending` marker, commit metadata rewrite and config/ref
layout interoperate with the manager's store.

## Deterministic tests

Run with the shared target directory (touch sources first as required and keep
`CARGO_INCREMENTAL=0`):

```sh
find crates -name '*.rs' -exec touch {} +
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target \
  cargo test -p hermes-tools --lib checkpoints::
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target \
  cargo test -p hermes-cli --test checkpoints_rollback --test checkpoints_cli
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target \
  cargo test -p hermes-rpc --test rollback
```

- `crates/tools/src/checkpoints/tests.rs`: settings parsing, ref resolution, temp git
  store init/legacy migration, ignored/large/self-store exclusions, max-snapshot trim,
  metadata refs, safe vs `--all` restore, oversize preservation, single-file/traversal/
  hash guards, fake-clock undo hints/taken-at/rewind decisions, profile rename rekeying
  and dispatcher pre-tool/ledger hooks. Git-dependent tests return early when `git` is
  unavailable.
- `crates/cli/tests/checkpoints_rollback.rs`: interactive `/rollback` list/restore (with
  chat-turn undo) and `hermes profile rename` checkpoint migration.
- `crates/cli/tests/checkpoints_cli.rs` (added test): manager-created store reported by
  `hermes checkpoints`, orphan prune removes project and metadata refs.
- `crates/rpc/tests/rollback.rs`: RPC `rollback.list`/`diff`/`restore`, hand-edit
  preservation, non-boolean `all` refusal, `--all`, and `/rollback` slash listing.

## Known gaps / not ported yet

- Windows orphan-project detection still cannot record the volume serial/file index on
  stable `std` (safe direction: no project is classified as orphan on Windows), and
  automatic pruning/config-driven `auto_prune` housekeeping (`maybe_auto_prune_checkpoints`)
  is not wired into startup; only explicit `hermes checkpoints prune` and the take-path
  trim/one-round drop are implemented.
- `/diff session` (checkpoint baseline diff) is exposed through the manager
  (`session_diff`) but not wired into CLI `/diff`; `/rollback` does not implement
  container-backend refusal (no container session scope in this port) or the CLI
  `gateway_side` remote rollback path.
- Whole-tree `/rollback` chat rewind in RPC uses the bounded session rewind; gateway
  messaging `/rollback` restores files without rewinding the transcript (no gateway
  session transcript rewind surface in the router).
- Nested repository file selection mirrors upstream refusal, but file-scoped rollback
  accepts a literal relative path rather than full git pathspec/glob syntax.
- Profile rename migration covers the checkpoint store, metadata refs and ledger; external
  integrations such as profile alias/gateway identity migrations remain in their existing
  slices.

## Depth 2 extension

See `AGENT_CORE_REMAINDER_DEPTH2_PARITY.md` for auto-prune maintenance (`maybe_auto_prune_checkpoints`, `auto_prune_from_config`), startup wiring, clear helpers and the footprint notice.

See `AGENT_CORE_REMAINDER_DEPTH3_PARITY.md` for the depth 3 extension (injectable prune clock, cron/daemon ticker housekeeping, non-CLI footprint notices, CLI `/diff session`, container-backend refusal and gateway transcript rewind).
