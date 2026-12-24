# Skills Hub remote adapters, project-local trust, view dedup and lock wiring

Bounded extension on branch `feat/skills-remote-depth` from `dev/port` (`9c25de0`), compared with
upstream `NousResearch/hermes-agent@403e2102`: `tools/skills_hub_{official,github,clawhub,
skillssh,sources,search,install}.py`, `tools/skills_sync_{bundled_ops,optional}.py`,
`tools/skills_tool_dedup.py`, `agent/skill_utils.py` project-skill discovery/quarantine,
`tools/file_tools_write_guards.py` lock path guard, `hermes_cli/skills_hub.py`,
`hermes_cli/main_agent_cmds.py` repair-official, and the matching upstream tests.

Existing local installs, security scans (`skills_guard`), trust-aware install policy, lock files,
follow-up guards and tests are preserved. Remote adapters are injectable and never touch the real
network in tests; the CLI enables them only when `HERMES_SKILLS_HUB_REMOTE=1` or an endpoint
override is configured, so offline/CI runs stay local.

## Implemented

### Injectable remote Skills Hub adapters (`crates/tools/src/skills_hub/`)

- **Guarded HTTP seam** (`http.rs`): pluggable `HttpClient` (default `ReqwestHttp` over blocking
  reqwest on a worker thread), `HubClient` re-checks every redirect hop through
  `web::safety::is_safe_url`, caps redirects at 5, resolves relative `Location`, blocks metadata
  and private targets unless private URLs are explicitly allowed, and strips
  `Authorization`/`Proxy-Authorization`/`Cookie` on cross-origin hops. `HERMES_ALLOW_PRIVATE_URLS`
  or `security.allow_private_urls` opts loopback fixtures in; metadata stays blocked.
- **Official optional skills** (`sources.rs::OfficialSource`): scans `optional-skills/`
  (or `HERMES_SKILLS_HUB_OPTIONAL_SKILLS`/`HERMES_OPTIONAL_SKILLS`), nested support skills
  excluded, binary assets preserved with dot/cache dirs skipped, path traversal refused,
  `metadata.hermes.upstream` catalog stubs fetched through GitHub and relabeled `trusted` with
  `upstream_repo`/`upstream_path`; local optional skills are `builtin`.
- **GitHub** (`GitHubSource`): default taps plus custom `taps.json` taps, provider auth headers
  (`GITHUB_TOKEN`/`GH_TOKEN`), contents-based search/inspect, pinned tree fetch (raw host with
  API contents fallback, symlink/non-blob SKILL.md rejection, unsafe path rejection, dot/bytecode
  skip, pinned `source_revision` only when complete), `current_revision` tree sha, repo-root and
  nested tree discovery, `TRUSTED_REPOS` trust resolution.
- **ClawHub** (`ClawHubSource`): listing search + exact slug fallback, cursor-paginated catalog
  for empty queries (bounded pages, no sleeps), identifier parsing (`slug`, `clawhub/slug`,
  `@owner/slug`, `clawhub/@owner/slug`, `owner/skills/slug`; GitHub-style paths rejected),
  owner-qualified detail/versions queries with mismatch rejection, inline/raw-URL file fallback
  and bounded ZIP download (`zip.rs`, stored/deflated, 25 MiB archive / 500 KiB per-file caps,
  unsafe member paths skipped); every skill is `community`.
- **skills.sh** (`SkillsShSource`): search API mapping to `skills-sh/owner/repo/path`
  identifiers with installs/repo/detail metadata, sitemap catalog fallback via guarded GET,
  GitHub-backed fetch with candidate dirs (`.agents/skills`, `.claude/skills`), tree discovery
  and generic `skills/` directory relabeling; explicit `skills-sh/` prefix required so bare
  GitHub identifiers stay GitHub-owned.
- **Direct URLs** (`UrlSource`): bare `.md` URLs only (well-known/index left alone), validated
  frontmatter/URL-slug name resolution with `awaiting_name` for reserved/missing names, support
  path extraction (`references`, `templates`, `scripts`, `assets`, `examples` + safe same-dir
  links) ignoring glob-shaped prose and failing closed on traversal, same-origin support fetch,
  missing support files skipped; always `community`.
- **Router and install/update seams** (`remote.rs`, `skills_hub.rs`): unified search with
  identifier dedup preferring higher trust and trust-first ordering; short-name resolution with
  exact-name hits (unique/unique-official) and ambiguity suggestions; one-adapter metadata+bundle
  resolution; `install_bundle` reuses quarantine staging, Skills Guard scan and trust policy
  (official/ official-upstream vs community/trusted, reserved origin markers never elevate
  publisher identifiers), records bundle metadata/source/identifier, and supports bundle
  download/update checks. Update checks report `invalid_install`/`orphaned` without fetching,
  short-circuit `up_to_date` when `source_revision` matches `current_revision`, otherwise fetch
  only adapters matching the recorded source and compare `bundle_content_hash`.
- **CLI** (`crates/cli/src/skills_hub_cmd.rs`): remote rows merged into `skills search`; remote
  install by identifier/URL with short-name resolution, official category derivation, URL
  `--name` handling and pinned source provenance; `skills check` uses the router; bundled
  identifiers restore built-ins instead of re-fetching; `skills repair-official` added.
  Endpoint overrides: `HERMES_SKILLS_HUB_{GITHUB_API_URL,GITHUB_RAW_URL,CLAWHUB_URL,SKILLS_SH_URL,
  OPTIONAL_SKILLS,REMOTE}`.

### Project-local trusted skills (`crates/config/src/skills.rs`, `skills_list.rs`, `skills_tool.rs`)

- `project_discovery` (default true), canonical `trusted_project_dirs`, `.git` dir/worktree
  ancestor discovery (depth 64, home excluded), `TERMINAL_CWD` inheritance, `.hermes/skills` and
  `.agents/skills` roots excluding the profile skills dir. Project roots are highest precedence
  (`project > local > create_dir > external`) and shadow same-named lower-tier skills; disabled
  when untrusted or discovery off. `SkillsTool::with_project_cwd` supports scoped/test surfaces.
- Project skills are scanned with `skills_guard::scan_skill(..., "project-local", ...)`;
  dangerous verdicts are quarantined from list/view/index; scan failures fail closed; verdicts are
  content-hash cached under `<profile>/cache/project_skill_scans` (never in the repo), so a fixed
  skill clears quarantine.
- Trusted project roots are treated as externally owned by the curator/background review and
  included in lock path roots; `untrusted_project_skills_root` reports counts for notice surfaces.

### Bundled/optional sync merge improvements (`crates/tools/src/skills_sync.rs`, `skills_sync/`)

- Renamed/recategorized bundled skill recovery: a manifest entry whose new destination is absent
  relocates a unique pristine copy from its old path (origin-hash match; user-modified copies and
  hub-lock-owned install paths are never moved) and then follows normal update logic.
- `ops.rs`: `remove_pristine_bundled_skills` preview/delete (manifest-tracked, unmodified, in
  bundled source only; deletions bounded to the skills tree), `bundled_skill_for_install` for
  bare/own-repo bundled identifiers, `ensure_bundled_skill` (present/restored/hub-shadowed;
  missing-file merge never overwrites user files, clears curator suppression, re-tracks manifest).
  Wired into `skills opt-out --remove [--yes]` and `skills install <builtin>`.
- `optional.rs`: optional-skill scan, byte-identical provenance backfill to the hub lock
  (`source: official`, `scan_verdict: backfilled`, metadata `backfilled_from`), restore with
  backups under `skills/.restore-backups/official-optional-*`, CLI `skills repair-official`.

### Repeat-view dedup registry (`crates/tools/src/skill_view_dedup.rs`, `skills_tool.rs`)

- Per-task `(resolved name, file_path)` content-digest cache (SHA-256), 200-entry FIFO cap,
  unchanged stub shape (`status: unchanged`, `dedup: true`, `content_returned: false`, message),
  setup-needed views never deduped, no task id never dedups, release helpers for replaced
  views/batches, reset on task/all (context compaction).
- `SkillsTool::with_task_id` scopes dedup; the dispatcher scopes skill tools to the session id
  and resets dedup on session reset; background review uses an unscoped tool (no dedup) and still
  marks reads for write guards.

### File-tool lock guards (`crates/tools/src/dispatcher.rs`)

- `write_file` and `patch` preflight (replace form and V4A update/add/delete/move targets on both
  sides of a move) resolve paths against the workspace root and call `skill_lock::path_refusal`;
  blocked calls include `Refusing to write to <path>: <reason>`. The same guard runs in the
  programmatic `invoke_internal` path (execute-code bridge) so it cannot be bypassed. Lock record
  (`skills/.usage.json`) and corrupted-record fail-closed behavior are covered; terminal already
  enforces `skill_lock::command_refusal` on foreground/background/programmatic paths.

## Gaps

- Remote adapters cover the bounded official/GitHub/ClawHub/skills.sh/direct-URL slice; the
  centralized Hermes index, LobeHub, browse.sh, well-known endpoints, GitHub App auth/gh CLI token
  fallback, ClawHub owner enrichment/OCR index, skills.sh detail-page scraping/security audit
  metadata, ClawHub retry/backoff sleeps and disk index caches are not ported.
- CLI `skills inspect` remains the local installed-skill inspector; there is no remote inspect or
  `skills update` command (update checks and bundle fetch seams are implemented).
- Project-local loading is profile/CLI/cwd based; gateway session-cwd pinning and slash-command
  untrusted notices beyond the helper are not wired. Project-tier provenance is reported through
  the external root path.
- `skill_view` dedup has no hook to the upstream spill-preview release call site in Rust's runtime;
  the release API exists and is tested, and reset runs on session reset.
- File-tool guards act on the local workspace/profile; remote/SSH backend write paths are not
  separately modeled (matching the existing local terminal/file tool scope).

## Tests

- `crates/tools/tests/skills_hub_remote.rs`: loopback HTTP fixture + fake `HttpClient` tests for
  official/GitHub/ClawHub/skills.sh/URL search/inspect/fetch, ZIP download, owner mismatch,
  metadata SSRF block, redirect/credential guard, bundle install trust policy (reserved-origin
  dangerous block), orphan/revision-skipping update checks and support-path extraction.
- `crates/cli/tests/skills_hub_remote.rs`: CLI loopback search/install/check/update_available and
  URL name handling through endpoint env overrides.
- `crates/tools/tests/skills_project_lock.rs`: dispatcher `write_file`/`patch`/V4A/record lock
  refusals and free-file allowance.
- Unit tests in `crates/config/src/skills.rs` (project root/trust/layout/precedence),
  `crates/tools/src/skills_list.rs` (project shadowing/quarantine/cache),
  `crates/tools/src/skills_tool.rs` (dedup + project cwd), `skill_view_dedup.rs`,
  `skills_sync.rs` (rename relocation), `skills_sync/{ops,optional}.rs`,
  `crates/cli/tests/{skills_hub_seam,skills_opt,skills_trust}.rs`.
