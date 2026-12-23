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
  list-archived|prune|pause|resume|ledger|rollback`; `hermes skills search|install|uninstall|
  check|audit [--deep]|list-modified|diff|reset|list|inspect|trust|untrust|tap`; `skills
  list`/`inspect` and `SkillsTool` read external/create_dir roots; `skill_view` bumps usage.
- **Hub/sync seams** (`crates/tools/src/skills_hub.rs`,
  `crates/tools/src/skills_sync.rs`): `.hub/lock.json` atomic provenance lock, name/path
  validation, bundle hashing symmetric with `skills_guard::content_hash`, quarantine staging +
  scan-gated local-directory install, uninstall path safety, audit log, orphaned/invalid
  update checks, audit targets; manifest-based bundled sync (`.bundled_manifest`), opt-out
  marker, curator suppression, external-root deference, user-modified skip, reset/restore,
  list-modified and unified diff. `skills opt-in --sync` seeds from `HERMES_BUNDLED_SKILLS`
  when configured.

## Gaps

- Remote Skills Hub registries/adapters (`skills_hub_github/clawhub/lobehub/skills-sh/
  well-known/official/...`), URL installs with SSRF-guarded fetch, and network update
  checks are not ported; local `skills search` covers installed/local catalog + hub lock
  entries, and installs accept local skill directories.
- Skills Hub remote OCR/dedup index, optional/bundled official repair (`repair-official`),
  publishing, snapshot export/import and whole-tree curator backup snapshots/rollback are
  not ported.
- `skill_lock::path_refusal` is not yet wired into the generic `write_file`/`patch` tools
  (they do not carry the active profile root); `skill_manage` and `terminal` enforce locks.
- `skill_view` repeat-view dedup registry (`skills_tool_dedup.py`) is not ported.
- Project-local trusted skill loading (`.hermes/skills`, `.agents/skills`) remains a runtime
  gap; `skills trust` only manages the config list.
- The LLM curator review/consolidation pass (`hermes curator run`) and plugin lifecycle
  hooks are not ported; deterministic prune/archive/adopt/lock/ledger flows are ported.
- Scanner rules are a Rust-regex-compatible subset (no look-around): a few context-sensitive
  upstream variants are simplified by hand (root-rm temp exemptions, SQL exec exemption,
  sudo event names, provider-key read list is static).
- External skill roots are read through the same no-follow scanning and foreground
  mutations work in place; background review may improve but never delete them.

## Tests

- `crates/config/src/skills.rs`: config parsing/path resolution/root precedence.
- `crates/tools/src/{skills_guard,skill_linter,skills_ast_audit,skill_usage,skill_ledger,skill_lock,skills_hub,skills_sync}.rs` unit tests.
- `crates/tools/src/skill_manage/tests.rs`: create_dir routing, external roots, locks/batch
  preflight, background ownership/consolidation/read-before-write/scan, lint warnings,
  ledger rollback, usage bumps.
- `crates/cli/tests/skills_curator.rs`, `crates/cli/tests/skills_hub_seam.rs`: CLI
  curator lock/pin/adopt/archive/restore/prune/ledger/rollback and hub install/search/audit/
  uninstall/check/bundled sync/reset/external listing.
