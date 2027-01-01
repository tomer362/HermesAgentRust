# Skills Manager, Curator Guards and Scanner Parity

Pinned upstream: `NousResearch/hermes-agent@403e2102`.

## Ported

- **Config and roots** (`crates/config/src/skills.rs`): `skills.create_dir` and
  `skills.external_dirs` parsing (`~`/`$VAR` expansion, relative to profile root),
  precedence local profile `skills/` -> `create_dir` -> `external_dirs`, `skills.ledger`,
  `skills.ledger_max_bytes`, `curator.prune_builtins`.
- **Skill manager guards** (`crates/tools/src/skill_manage.rs`,
  `crates/tools/src/skill_lock.rs`): user lock refusal for every mutating action on locked
  skills (single, batch preflight and foreground/autonomous alike; corrupt sidecar fails closed
  for autonomous passes only), background-review ownership delete guard (pinned, external,
  protected built-in, hub, bundled, `created_by: agent` opt-in with fail-closed unreadable
  provenance), consolidation fail-closed `absorbed_into`, recoverable archive on autonomous
  delete, read-before-write marks and `_read_before_write_required`, plus the deterministic
  command/lock guard (redirections, file verbs, in-place editors, find -exec, git mutations,
  archives, inline interpreter writes, `hermes curator unlock`) wired into `terminal`.
  `path_refusal` is available for file-tool wiring (see gaps).
- **Linter and scanner** (`crates/tools/src/skill_linter.rs`,
  `crates/tools/src/skills_guard.rs`, `crates/tools/src/skills_ast_audit.rs`): advisory
  SKILL.md/package linter (frontmatter, metadata, author caps, platforms, body budget, shell
  utility references, missing When to Use, incident-log density, dangling links, POSIX
  primitives, forbidden files, references sprawl); Skills Guard regex scanner across
  injection/exfiltration/destructive/persistence/network/obfuscation/execution/traversal/
  mining/supply-chain/privilege/agent-config/credential categories, invisible unicode, padded
  off-screen code, structural limits and symlink-escape checks, trust-aware verdicts and
  install policy, `content_hash`; skill-only credential rules (Hermes `.env` load and
  model-provider key reads upgraded to high); opt-in Python AST-style audit for dynamic
  import/attribute access with lexer-validated syntax.
- **Curator delete/lock/ownership and audit edges**: pins resolve by bare name, directory name
  and exact relative path; lock preflight checks every mutating action/batch op with strict
  sidecar fail-closed only for autonomous passes; background delete guard treats nested external/
  project paths as externally owned and refuses pinned/unmanaged/hub/bundled/external records;
  archive uses the skill directory name for timestamp collisions and refuses pins keyed by either
  name; restore searches nested legacy archive layouts and falls back to frontmatter names;
  audit ledger complete-package capture/rollback fills missing support files from the newest
  curator backup for delete/archive/purge (including historical hollow entries), and background
  write scan baselines key findings on full source lines + severity/file/pattern instead of
  truncated match text.
- **Usage and audit ledger** (`crates/tools/src/skill_usage.rs`,
  `crates/tools/src/skill_ledger.rs`): `.usage.json` sidecar with atomic writes,
  cross-process/thread locking, strict reads for lock guards, counters, `created_by`
  provenance (`agent` only from background review, `learn` foreground), `pinned`/`locked`,
  lifecycle state, archive/restore, local/create_dir/external/hub/bundled provenance,
  curated/unmanaged/usage reports, adopt; JSONL content-addressed audit ledger with blob
  store, delta rows, actor tagging, compaction, bounded size/trim/GC, path-validated
  fail-closed single-entry rollback with pre-rollback safety entry.
- **CLI** (`crates/cli/src/curator_cmd.rs`, `crates/cli/src/skills_hub_cmd.rs`):
  `hermes curator status|usage|pin|unpin|lock|unlock|list-unmanaged|adopt|archive|restore|
  list-archived|prune|purge|pause|resume|ledger|rollback|backup|run`; `hermes skills
  search|install|uninstall|check|update|audit [--deep]|list-modified|diff|reset|list|inspect|
  trust|untrust|tap`; `skills list`/`inspect` and `SkillsTool` read external/create_dir roots;
  `skill_view` bumps usage. Curator purge (`--days`, `--dry-run`, `--yes`) deletes archived skills
  older than `curator.archive_ttl_days` using the newer of `archived_at` and directory mtime,
  refuses symlink/non-directory archive entries, captures complete-package before-blobs and
  appends a user-actored `purge` ledger row that `curator rollback` restores; ledger rollback
  previews print the touched file count. `skills trust` skill-counting skips symlinked skills/roots
  with bounded recursion.
- **Curator review pass + whole-tree backups** (`crates/tools/src/curator.rs`,
  `crates/tools/src/curator_runner.rs`, `crates/tools/src/curator_backup.rs`,
  `crates/cli/src/plugin_lifecycle.rs`): deterministic stale/archive/reactivate transitions
  (cron-reference/lock/pin protection, first-sight seed/reanchor), injectable
  `CuratorReviewRunner` seam with prompt + dry-run banner, candidate filtering (no
  bundled/disabled), consolidated-vs-pruned classification from structured YAML / absorbed_into
  declarations / tool-call audit, per-run `logs/curator/<stamp>/run.json` + `REPORT.md` +
  `cron_rewrites.json`, cron `skills`/`skill` rewrite, `.curator_state` updates,
  `on_skill_lifecycle`/`post_curator_run` plugin hook wiring. The production
  `AuxiliaryCuratorRunner` (`curator_runner.rs`) runs the review on the `auxiliary.curator`
  task with the legacy `curator.auxiliary` fallback and main-route default, exposes only
  `skills_list` / `skill_view` / `skill_manage` as OpenAI-style tool schemas, executes the
  bounded tool-call loop (32 turns, 64 KiB tool-result cap) through the background-review
  `SkillManage` guards and marks `skill_view` reads for read-before-write, records structured
  calls (including `absorbed_into`) for classification/reports, and surfaces model/provider/
  timeout/error metadata; CLI `curator run` uses it for `--consolidate` and passes the dry-run
  banner on `--dry-run`. Snapshots tar.gz the skills tree
  under `.curator_backups/<utc-id>/` with manifest + cron capture, excluded internals/transients,
  retention pruning, safety-snapshot-first undoable rollback with traversal/link-rejecting tar
  reader, excluded-subtree carry-over and live cron skill-link restore; CLI
  `curator backup`, `curator run [--dry-run|--consolidate]`, `curator rollback --list|--id <snap>|--yes`.
- **Hub/sync seams** (`crates/tools/src/skills_hub.rs`,
  `crates/tools/src/skills_sync.rs`): `.hub/lock.json` atomic provenance lock, name/path
  validation, bundle hashing symmetric with `skills_guard::content_hash`, quarantine staging +
  scan-gated local-directory install, uninstall path safety, audit log, orphaned/invalid
  update checks, audit targets; manifest-based bundled sync (`.bundled_manifest`), opt-out
  marker, curator suppression, external-root deference, user-modified skip, reset/restore,
  list-modified and unified diff. `skills opt-in --sync` seeds from `HERMES_BUNDLED_SKILLS`
  when configured.

### Depth slice 4 (background runner, backup durability, scanner context variants)

- **Curator background execution seam** (`crates/tools/src/curator.rs`, `crates/cli/src/curator_cmd.rs`):
  `run_curator_review` is split into deterministic `prepare_curator_run` (snapshot, transitions,
  initial `.curator_state` with `run_count`) and `finish_curator_run` (LLM pass, report, final
  summary); `run_curator_review_background(profile, options, runner, spawner)` hands the finish
  closure to an injectable `CuratorBackgroundSpawner` (`ThreadCuratorSpawner` spawns one named
  detached thread; tests capture and run it deterministically) and returns `background: true`
  with `final_summary`/`report_dir` empty until the task completes. CLI `curator run --background`
  prints upstream's "llm pass running in background — check `hermes curator status` later" and
  `--background --synchronous` keeps the foreground path. Background runs leave the CLI
  `post_curator_run` plugin hook unnotified (the foreground hook wiring is unchanged).
- **Backup snapshot durability and cross-device moves** (`crates/tools/src/curator_backup.rs`):
  snapshots fsync the archive, manifest, cron capture, snapshot directory and backups directory;
  rollback syncs each extracted file and the restored skills directory. `move_path` wraps
  `rename` with a cross-device (`EXDEV`/`ERROR_NOT_SAME_DEVICE`) copy-then-remove fallback
  (recursive dirs/files, symlinks on Unix, destination cleanup on copy/source-removal failure)
  and is used for rollback staging, unrestored staging retention, excluded-subtree carry-over
  and unstaging; `move_path_with` is the injectable rename seam tested with forced EXDEV.
- **Scanner rule context variants** (`crates/tools/src/skills_guard.rs`): `destructive_root_rm`
  checks every operand of `rm -rf` (not only the first): exact temp/package-cache roots
  (`/tmp`, `/var/tmp`, `/dev/shm`, `/run`, `/var/lib/apt/lists`,
  `/var/cache/{apt,apk,yum,dnf}` with word/slash suffix), `..` parent escapes inside exempt roots
  rejected, later bare `//` tokens skipped as comment openers while later operands still check,
  first-operand `//` and `--no-preserve-root /` flagged; `exec_string` matches `exec("...")`
  broadly and exempts only upper-case SQL statement keywords followed by a word boundary (code
  strings and lower-case `pragma`/`PRAGMATIC` stay flagged, method `.exec` excluded as upstream);
  `sudo_usage` tests cover `sudo.request`/`sudo.respond`/`sudo.expire` exemption versus bare
  `sudo.`/active invocations. Provider-key read upgrades now derive the key set from built-in
  provider profiles (`key_env` plus credential aliases) plus `HERMES_ANON_API_SECRET` and
  `TOKENPLAN_API_KEY`, excluding user-owned `CLAUDE_CODE_OAUTH_TOKEN`.

## Gaps

- Remote Skills Hub registries/adapters, URL installs, update checks, project-local trusted
  skill loading, view dedup and file-tool lock wiring are covered by the bounded follow-up
  slice in [`SKILLS_REMOTE_PROJECT_PARITY.md`](SKILLS_REMOTE_PROJECT_PARITY.md).
- Skills Hub publishing, snapshot export/import and shared remote index caches are covered by
  the follow-up parity doc; remote adapters (official/GitHub/ClawHub/skills.sh/URL,
  Hermes index, LobeHub/browse.sh/well-known) are ported in `skills_hub/`.
- `skill_manage` and `terminal` enforce locks; `write_file`/`patch` path-refusal wiring is
  covered in the follow-up parity doc.
- The production curator runner is bounded to 32 tool-call turns and three skill tools (no
  terminal), sends the review prompt as one user turn, and truncates only the stored final
  summary (240 chars) / tool results (64 KiB) while retaining full structured arguments for
  classification and reports. `curator run --background` now hands the LLM/report phase to a
  detached thread through `CuratorBackgroundSpawner`; the CLI process exiting ends a daemon
  thread early (upstream parity), background runs skip the CLI `post_curator_run` plugin hook,
  and the state/report updates land asynchronously. Backup snapshots use a pure-Rust
  ustar/flate2 writer/reader instead of Python `tarfile`; snapshot directory/file fsync and
  cross-device move fallback are wired, and cron restore rewrites only `skills`/`skill` fields.
- Plugin shell hooks (`hooks:` config), plugin manifest `platforms` runtime gating and plugin
  lifecycle hook subscriptions in gateway/RPC turns remain bounded gaps (`default_platforms`
  and gateway/RPC plugin-host tool+skill loading are wired); `on_skill_lifecycle` forwarding is
  best-effort async and plugin skills stay read-only inside the plugin directory.
- Scanner rules are a Rust-regex-compatible subset (no look-around); root-rm temp exemptions,
  SQL exec exemption, sudo dotted event names and provider-key read names (built-in profiles plus
  extras) now follow upstream context variants. Remaining approximations: some
  `deception_hide`/`forget_rules` contextual exemptions and `hermes_env_dotenv` balanced-argument
  spans are hand-approximated; plugin-provider keys registered at runtime are not in the static
  built-in profile scan set. Secrets metadata is the static credential/exfiltration finding
  subset rather than the external NVIDIA SkillEvaluator binary. Python source decoding uses a
  bounded lexical cookie decoder (utf-7/latin-1/cp1252/utf-16) instead of the full `tokenize`
  module; scan-baseline aliases/hardlinks are approximated by whole-skill path scope rather than
  inode-level alias discovery.
- External skill roots are read through the same no-follow scanning and foreground
  mutations work in place; background review may improve but never delete them.

## Tests

- `crates/config/src/skills.rs`: config parsing/path resolution/root precedence.
- `crates/tools/src/{skills_guard,skill_linter,skills_ast_audit,skill_usage,skill_ledger,skill_lock,skills_hub,skills_sync,curator_backup}.rs` unit tests.
- `crates/tools/src/curator_runner.rs` unit tests: scripted fake chat loop, view marks +
  background patch/create/delete guards, classification/report output, bounded turns, unknown
  tool refusal, backend error surfacing, dry-run prompt.
- `crates/config/src/auxiliary_config.rs`: `auxiliary.curator` > legacy `curator.auxiliary` >
  main route precedence.
- `crates/tools/src/skill_manage/tests.rs`: create_dir routing, external roots, locks/batch
  preflight, background ownership/consolidation/read-before-write/scan, lint warnings,
  ledger rollback, usage bumps.
- `crates/tools/tests/curator_depth.rs`: classification/reconciliation, prune-only transitions
  with dry-run/reports, fake consolidation runner, cron rewrites, snapshot rollback undoability.
- `crates/cli/tests/skills_curator.rs`, `crates/cli/tests/skills_hub_seam.rs`: CLI
  curator lock/pin/adopt/archive/restore/prune/ledger/rollback/run/backup/rollback-snapshot,
  loopback fake-HTTP production auxiliary runner (tool calls + consolidation + dry-run),
  post_curator_run plugin hook; hub install/search/audit/uninstall/check/bundled sync/reset/
  external listing; follow-up remote/project/opt tests are listed in
  `SKILLS_REMOTE_PROJECT_PARITY.md`.
- Slice-4 tests: `curator_depth.rs` background spawner/auto-transitions/report completion,
  `curator_backup.rs` cross-device fallback/cleanup, `skills_guard.rs` root-rm/SQL-exec/sudo
  event/provider-key list tests, `crates/cli/tests/skills_curator.rs` background flag output.
- Added depth tests: `skills_usage.rs` archive collision/recursive restore/pin-by-dir-name,
  `skill_ledger.rs` complete-package fill from curator backup, `skills_sync.rs` category
  descriptions/orphan backup/manifest provenance and `skills_sync/ops.rs` external deferral plus
  leftover-link refusal, `crates/cli/tests/skills_depth.rs` config/browse/snapshot/publish,
  `crates/cli/tests/skills_curator.rs` purge TTL/dry-run/ledger rollback and
  `crates/cli/tests/skills_trust.rs` symlink containment.
