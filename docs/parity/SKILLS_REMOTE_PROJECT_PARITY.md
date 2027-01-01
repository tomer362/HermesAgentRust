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

### Depth slice 3 (router orchestration, GitHub rate limits, skills.sh retries/stale cache, CLI failure classification)

- **Router orchestration** (`skills_hub/remote.rs`, `sources.rs`, `hermes_index.rs`):
  `SkillSource::is_available` with `HermesIndexSource` availability; when the centralized index is
  available for `all`/provider-filtered search, the external API registries it covers
  (`github`, `skills-sh`, `clawhub`, `lobehub`, `well-known`) are skipped. An empty index result for
  a non-empty query consults the displaced registries (`skills-sh`, `clawhub`, `lobehub`,
  `well-known`; never GitHub) under a separate 8s fallback budget, while provider-filter misses
  skip fallback. Fan-out runs in a bounded detached worker pool with an overall 30s wall-clock
  deadline (injectable via `with_overall_timeout`/`with_index_miss_fallback_budget`), reporting
  sorted `timed_out` source ids through `search_with_progress_timed` / `BrowsePage::timed_out`
  and per-source progress; `is_rate_limited`, `source_is_available`,
  `source_is_rate_limited`, `rejected_credentials` and `inspect_with_source` expose adapter
  status. CLI `skills browse` labels slow skipped sources; dashboard hub search returns
  `timed_out` and hub sources reports live index availability / GitHub rate-limit state.
- **GitHub adapter depth** (`skills_hub/sources.rs`): API GET retries rate-limit 403/429 and 5xx
  failures up to 3 attempts with `Retry-After` / `X-RateLimit-Reset` (clamped 60s) or
  exponential backoff capped 30s through an injectable sleeper and clock, flags terminal
  rate-limit exhaustion, keeps the 401 credential chain, and treats a raw-host transport failure
  as permanently API-fallback for that source. Tap skill listings are cached in the shared
  `IndexCache` (keyed by repo/path/bucket, with `with_cache`), repo-root `skills.sh.json`
  grouping sidecars stamp `extra.category` (falling back to the tap bucket), and the default tap
  list includes the science bucket taps. `HttpResponse::header` is case-insensitive.
- **skills.sh adapter depth** (`skills_hub/sources.rs`): sitemap walks send `Accept-Encoding: gzip`
  and retry failed shards up to 5 attempts with injected/no-op-capable exponential sleeps
  (2/4/8/8s), never publishing partial shard holes; search, detail-page, sitemap and featured
  listing caches fall back to stale disk entries when a refresh fails.
- **CLI hub error classification** (`crates/cli/src/skills_hub_cmd.rs`): failed installs/updates
  classify stale index entries (metadata resolved but files gone, unless rate-limited or
  credentials were rejected), rejected GitHub credentials, and GitHub rate-limit exhaustion with
  upstream hint text and non-zero exits.
- **Curator CLI/archive/trust edges** (`crates/cli/src/curator_cmd.rs`, `skills_trust.rs`,
  `skill_usage.rs`, `skill_ledger.rs`): `hermes curator purge [--days N] [--dry-run] [--yes]`
  deletes archived skills older than `curator.archive_ttl_days` (or `--days`, disabled at 0),
  using the newer of the archived usage record timestamp and directory mtime, capturing
  complete-package before-blobs and appending a user-actored `purge` ledger row that
  `curator rollback` restores; rollback previews print the touched file count. `skills trust`
  skill counting ignores symlinks/escape roots and bounds recursion.

### Follow-up depth slice (roots, readiness/preprocessing, guidance, scanner and hub depth)

- **Project/external roots and same-tier resolution** (`crates/tools/src/skills_list.rs`,
  `skills_tool.rs`): roots resolve in shared precedence (`project > local > create_dir >
  external_dirs`), lower-tier copies are shadowed, byte-identical same-root copies prefer the
  shallowest path, and different same-tier skills sharing a declared name stay loadable under
  their exact relative path (`declared_name` retained for ambiguous inspect/view errors). Local
  root symlinks are rejected and project/external scans never follow symlinked skill dirs or
  `SKILL.md` files, confining reads to configured roots. `skill_view` ambiguity now requires an
  exact relative path/permitted alias and reports `load_names`/`matches`.
- **Readiness, secret-capture seam and preprocessing** (`crates/tools/src/skills_readiness.rs`,
  `skills_preprocessing.rs`, wired into `skill_view`): required env extraction merges
  `required_environment_variables`, `setup.collect_secrets` and legacy
  `prerequisites.env_vars` (validation, prompts, help, `required_for`, optional), checks profile
  `.env`/profile-process secret persistence and `required_credential_files`, emits
  `setup_needed`/`setup_skipped`/`readiness_status`/`missing_*`/`setup_help`/`setup_note` and a
  remote-backend suffix; a deterministic `SecretCapture` callback seam prompts missing secrets
  (skipped/failed capture keeps `setup_needed`); template-variable substitution
  (`${HERMES_SKILL_DIR}`, `${HERMES_SESSION_ID}`) and opt-in inline ``!`cmd``` expansion with a
  bounded timeout/output cap and injectable `InlineShellRunner`, never executing for community
  hub installs (owning hub lock, unreadable lock fails closed) or when disabled.
- **Per-session catalog cache** (`skills_tool.rs`): disk catalog scans are cached per
  profile/project/session identity keyed by root tree signatures (mtime + child-dir names +
  `SKILL.md` mtime/size, depth-bounded) + disabled set + platform, 30s TTL, shared clones, capped
  entries and `clear_skills_cache()` reload hook; nested installs/removals/frontmatter edits
  invalidate immediately without sleeps; plugins append after the cached disk catalog.
- **Hermes-agent help guidance** (`crates/tools/src/dispatcher.rs`): upstream
  `HERMES_AGENT_HELP_GUIDANCE` / `_NO_SKILLS` constants are emitted in the stable system-prompt
  prefix; the `skill_view(name='hermes-agent')` pointer variant is selected only when `skill_view`
  is offered and the rendered `## Skills` index contains `hermes-agent`.
- **Scanner depth** (`crates/tools/src/skills_guard.rs`): Markdown inline-link destinations are
  masked only in prose (fenced/indented/container code blocks still scan traversal arguments);
  Python lexical views distinguish docstrings/comments/strings from code for
  `python_os_environ`/`hermes_env_dotenv` and provider-key read upgrades (f-string expressions
  count, literal parts don't; lexer/string failures fail closed); PEP 263 coding cookies
  (utf-7, latin-1/cp1252, utf-16, unsupported/idna fallback), invalid-UTF-8 and NUL-byte views
  keep scanning while reporting CR/LF-aware line numbers and merging highest severity; missing
  `other_agent_config_mod_shell`, case-sensitive token rules (`ghp_`, `sk-`, `AKIA`, `glpat-`,
  Ruby `ENV`), all-caps env-name/Solana exemptions for `hardcoded_secret`, active-only `sudo`
  dotted-event filtering, concealment/negation exemptions and comment/denylist path severity
  demotion are covered.
- **Hub publish, snapshot, browse and config** (`crates/tools/src/skills_hub/publish.rs`,
  `snapshot.rs`, `remote.rs`, `http.rs`; `crates/cli/src/skills_hub_cmd.rs`,
  `crates/cli/src/skills_config_cmd.rs`): `HttpClient`/`HubClient` gained a guarded PUT seam;
  `skills publish` validates `SKILL.md` description, scans with Skills Guard (refuses dangerous),
  and publishes via GitHub fork -> branch -> per-file contents PUT -> PR using `GitHubAuth`
  headers (`--repo`/token required), reporting ClawHub manual-submission; `skills snapshot
  export|import` serializes installed hub skills (category from install path) + taps to a file or
  `-` stdout and restores taps then re-installs each identifier with failure exit code; `skills
  browse` paginates selected adapters official-first with identifier trust dedupe, page nav and
  source counts; `skills config` lists all skills (disabled included) and supports global or
  `--platform` `--enable`/`--disable` through the essential-skill guard plus `--json`.
- **Adapter cache/concurrency seams** (`skills_hub/sources.rs`, `remote.rs`, `cache.rs`):
  `SkillsShSource` shares the `.hub/index-cache` disk cache for search results, detail pages,
  complete sitemap catalogs and homepage featured fallback (bounded/partial walks are not
  cached); `HubRouter` fans selected adapters out through a bounded worker pool with deterministic
  source-order merge, panic isolation, per-source progress callback
  (`search_with_progress`), provider filtering before counts/dedupe and paginated `browse`.
- **Bundled manifest sync edges** (`skills_sync.rs`, `skills_sync/ops.rs`): category
  `DESCRIPTION.md` seeding (opt-out seeds only essential categories), orphan `.bak` recovery
  before classification, provenance-preserving manifest cleanup (active/archived copies keep
  their built-in entry), strict skills-root scope guard on pristine removal, external-dir
  deferral in `ensure_bundled_skill`, and symlink/junction refusal in leftover directories.

### Follow-up depth slice (remote adapters, inspect/update, metadata)

- **Centralized Hermes index** (`crates/tools/src/skills_hub/hermes_index.rs`): ranked search
  (exact name > prefix > provider > whole-word > substring, index order tiebreak) with provider
  filters (`--source nvidia|openai|anthropic|...`), zero-API metadata inspect, fetch through
  `resolved_github_id` / `repo/path` fallback (skills.sh tree discovery, official upstream
  metadata, shared `skills` slug relabel), and a 6h disk cache under
  `skills/.hub/index-cache/hermes-index.json` with stale fallback on fetch failure
  (`HERMES_SKILLS_HUB_HERMES_INDEX_URL` override).
- **Well-known endpoints / LobeHub / browse.sh** (`crates/tools/src/skills_hub/registries.rs`):
  `/.well-known/skills/index.json` discovery (index URL query normalization, explicit
  `well-known:` identifiers with `#fragment` round-trip, advertised-file fetch with unsafe path
  rejection, inspect from SKILL.md frontmatter); LobeHub agent catalog search/inspect and
  agent JSON -> SKILL.md conversion (tags/systemRole/Instructions; `HERMES_SKILLS_HUB_LOBEHUB_URL`);
  browse.sh catalog search/inspect with metadata extras (`slug`, `hostname`, `category`,
  `source_url`, `recommended_method`, `proxies`, `install_count`), detail `skillMdUrl` resolution
  with `raw.githubusercontent.com` source fallback (`HERMES_SKILLS_HUB_BROWSE_SH_URL`).
- **Owner enrichment and marketplace metadata** (`skills_hub/sources.rs`): ClawHub
  `enrich_owners` batch lookup with bounded immediate retries (no sleeps), 50-consecutive-failure
  abort and optional budget, exposed through `SkillSource::enrich_owners`/`HubRouter::enrich_owners`;
  skills.sh detail-page parsing for weekly installs, install command, page/prose titles and
  `security_audits` (agent-trust-hub/socket/snyk) merged into inspect extras and bundle metadata.
  GitHub tap provider labels (`extra.provider`) and provider-filtered tap scanning.
- **Scan provenance + secrets metadata** (`skills_guard.rs`, `skills_hub.rs`): cached scan
  results under `skills/.hub/scan-cache` keyed by content digest + source identity + scanner
  version, `scan_skill_cached` attestation (`bundle_hash`, `scanner_version`, `source`,
  `source_url`, `trust_level`, `verdict`, `findings`, `rules`, `scanned_at`, `fresh`,
  `secrets_findings`), `source_url_for_bundle`, lock `scan_provenance` persisted on install
  and printed by `skills install` with a possible-credentials warning. Hub audit now uses
  `untrusted_scan_source` so reserved publisher identifiers never elevate trust. The bundle's
  human-facing `source_url` is stored on the lock entry and audit rows (install/blocked/update/
  uninstall) with `operation` and `previous_source_url` on updates; ClawHub, skills.sh,
  LobeHub, well-known and browse.sh bundles populate source URLs, lock `installed_at` is
  preserved across updates, and `skills update` prints the new source URL.
- **Shared index cache and retry/backoff** (`skills_hub/cache.rs`, `skills_hub/http.rs`,
  `skills_hub/sources.rs`, `skills_hub/registries.rs`): `IndexCache` stores atomic
  cross-process JSON files under `skills/.hub/index-cache/` with mtime TTL (1h), stale-read
  support, sibling file lock and `.hub/.ignore`; ClawHub listing search, complete catalog walks,
  LobeHub index/agent details and browse.sh catalog/details share it across processes. ClawHub
  retries transport/429/5xx with `Retry-After` (numeric or HTTP-date, clamped) and exponential
  backoff for detail/listing/catalog/raw support/owner enrichment/ZIP download (capped at 15s,
  sleeps only between attempts through an injectable sleeper), and refuses to cache partial or
  bounded catalog walks.
- **GitHub credential chain** (`skills_hub/github_auth.rs`, `http.rs`, `sources.rs`):
  `GITHUB_TOKEN`/`GH_TOKEN` (profile secret scope) -> `gh auth token` with token env stripped,
  10s bounded -> GitHub App RS256 JWT (PKCS#8 and wrapped PKCS#1 keys) + installation token POST
  with expiry cache -> anonymous; 401 responses reject the credential and retry the request
  with the next method/anonymous, exposing rejected labels for callers. `HubClient` gained a
  guarded POST seam for the installation-token exchange; existing redirect/SSRF/credential
  containment behavior is preserved.
- **CLI remote inspect/update** (`crates/cli/src/skills_hub_cmd.rs`): `skills inspect` falls
  back to configured remote adapters for non-local identifiers (metadata/tags/extra labels,
  security audits, first-50-lines SKILL.md preview, `--json`); `skills update [name] [--force]`
  fetches updates pinned to the recorded source registry, skips locally edited skills unless
  `--force`, and reaches reinstall through `reinstall_bundle` without using `--force` as a
  scan-gate override; `skills search --source` accepts new adapter ids and provider filters.
- **Plugin skills, platforms + lifecycle hooks** (`skills_tool.rs`, `skill_usage.rs`,
  `crates/cli/src/plugin_lifecycle.rs`, `plugins/*`, gateway/RPC turn preparation):
  `plugin:<namespace>:<skill>` prefix normalization, namespace validation, bundle-context
  sibling banner, stale-entry self-heal error, known-plugin missing-skill `available_skills`,
  usage reporting includes `provenance: "plugin"` rows (never curated), `on_skill_lifecycle`
  observer seam fired after committed usage writes
  (created/loaded/patched/edited/installed/stale/archived/restored) and forwarded to the loaded
  plugin host in CLI chat and curator runs. `register_tool(default_platforms=...)` is forwarded
  by the worker and stored on `PluginToolRegistration`; `PluginHost::toolset_default_platforms`
  applies the upstream union/everywhere rule and `plugin_tools_for_platform` filters turn tool
  sets. `attach_profile_plugins` loads the host and attaches platform-allowed plugin tools and
  read-only plugin skills to `Tools`; CLI chat, gateway turn preparation and RPC
  `ProfileBackend` all use it (gateway/RPC keep the host alive for the turn).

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

### Depth slice 4 (ClawHub budget/concurrency, session cwd/notices/secret prompts, publish/config)

- **ClawHub catalog budget + owner enrichment workers** (`skills_hub/sources.rs`,
  `tests/skills_hub_depth.rs`): interactive full-catalog walks (`max_items > 0`) stop at the
  upstream 12s wall-clock budget (`CLAWHUB_CATALOG_WALK_BUDGET`, injectable clock via
  `with_now`/`with_catalog_budget`) and never cache a budget-cut partial walk; the offline index
  builder (`max_items == 0`) stays unbounded. `enrich_owners` runs a bounded worker pool
  (`CLAWHUB_OWNER_ENRICH_WORKERS` = 30, `with_owner_workers`) with at most `workers` lookups in
  flight, dispatches no new lookup past the deadline, drops an in-flight result arriving past it,
  keeps the 50-consecutive-failure abort and reports deterministic counts with fake clock/HTTP.
- **Project-local session cwd pinning and notices** (`crates/tools/src/dispatcher.rs`,
  `skills_readiness.rs`, `crates/config/src/skills.rs`, `crates/sqlite/src/session_resources.rs`,
  `crates/gateway/src/api_server/mod.rs`, `crates/rpc/src/backend.rs`, `crates/cli/src/`):
  `Tools::with_project_cwd` rebuilds `skills_list`/`skill_view` with the turn's project cwd (maps
  to `SkillsTool::with_project_cwd`); gateway turns read the stored session workspace via
  `session_stored_cwd` (or `TurnSurfaces.project_cwd`), RPC `ProfileBackend` pins `request.cwd`,
  and CLI chat pins the workspace/current dir. `untrusted_project_skills_root_for`,
  `project_skills_notice_for` and `project_skills_notice_for_profile` add explicit-cwd trust
  notices with upstream loaded/untrusted wording; CLI chat startup, interactive `/skills list`
  and RPC `/skills` surface them. `secret_capture_with_prompt` builds a callback that trims and
  persists a prompted value to the profile `.env`; `Tools::with_skill_secret_capture` forwards it
  to both skill tools. CLI interactive TTY chat attaches a line-oriented terminal callback
  (`skills_secret_prompt.rs`); RPC `ProfileBackend` bridges `PromptClient::prompt_value("secret")`
  to the callback on multi-thread runtimes (current-thread/headless fails closed); gateway
  `TurnSurfaces.secret_capture` is the hook, left `None` on unattended/streaming surfaces.
- **Publish prompt + config checklist/flag parity** (`crates/cli/src/skills_hub_cmd.rs`,
  `skills_config_cmd.rs`, `crates/cli/src/main.rs`): `skills publish` prompts once for a GitHub
  token on an interactive TTY when the env/`gh`/App chain is anonymous, persists `GITHUB_TOKEN`
  to the profile `.env` and retries with the PAT; injected `publish_with_prompt`/`prompt_publish_auth`
  seams cover prompt capture and blank/cancel/non-interactive fallback to the existing error hint.
  `skills config` adds repeatable `--enable-category`/`--disable-category` (category expansion
  with essential-skill protection, unknown category error) and `--interactive` numbered text
  checklist (platform choice, individual vs category modes, toggle list, essential guard) alongside
  the existing flags/JSON listing.

## Gaps

- Remote adapters now cover official/GitHub/ClawHub/skills.sh/URL plus the centralized Hermes
  index, LobeHub, browse.sh and well-known endpoints, ClawHub owner enrichment, skills.sh detail
  security-audit metadata and cached scan provenance, the GitHub PAT/`gh`/GitHub App credential
  chain with rejected-token retry, GitHub 403/429 rate-limit waits with `Retry-After` /
  `X-RateLimit-Reset` serialized through injectable sleeper/clock and terminal exhaustion flags,
  tap-listing disk caches + `skills.sh.json` grouping sidecar, router index-skip/index-miss
  fallback budgets/overall timeout + timed-out reporting, skills.sh sitemap shard retries/gzip
  headers and stale cache fallback, ClawHub 429 `Retry-After` backoff and shared cross-process
  disk caches for ClawHub/LobeHub/browse.sh/GitHub taps plus Hermes index, ClawHub interactive
  catalog wall-clock budget and bounded owner-enrichment workers (slice 4).
- CLI `skills update` requires remote adapters enabled and runs synchronously; no TUI/gateway
  update confirmation surface. Remote `skills inspect` requires metadata or a bundle from the
  configured router; local-skill inspection is unchanged.
- Project-local session cwd pinning, slash-command untrusted notices and interactive secret
  prompts are wired for CLI chat/TTY, RPC multi-thread `PromptClient("secret")` and gateway
  `TurnSurfaces.secret_capture`; remaining limits: CLI prompt input echoes the typed value (no
  masked termios prompt), gateway API streaming/local-viewer masked secret overlay is not wired
  (`TurnSurfaces.secret_capture` stays `None` there, headless fail-closed), and RPC on a
  current-thread runtime falls back to the fail-closed unsupported hint. Project-tier provenance
  is still reported through the external root path.
- `skills publish` now prompts on interactive TTYs for the PAT when the credential chain is
  anonymous (non-interactive runs keep the existing error hint; prompt input is not masked).
  `skills config` offers structured flags plus a numbered text checklist instead of the upstream
  curses UI; `skills browse` still requires remote adapters enabled (offline local browse remains
  `skills list`).
  `skills search`/`browse` now apply the Hermes-index source skip / index-miss fallback budget
  and skills.sh caches fall back to stale entries on fetch error.
- Scanner rule simplifications without look-around remain (some `deception_hide`/`forget_rules`
  contextual exemptions are approximated by hand; Python tokenization is a bounded lexical view
  rather than a full tokenizer); linter rule set matches upstream `skill_linter.py` (no
  additional linter rules added in this slice).
- `skill_view` dedup has no hook to the upstream spill-preview release call site in Rust's runtime;
  the release API exists and is tested, and reset runs on session reset.
- File-tool guards act on the local workspace/profile; remote/SSH backend write paths are not
  separately modeled (matching the existing local terminal/file tool scope).
- Plugin skills remain read-only and constrained to the plugin directory's `SKILL.md`; plugin
  manifest `platforms` runtime gating and gateway/RPC plugin lifecycle-hook subscriptions stay
  gaps (gateway/RPC turn tool/skill loading is wired; desktop/ACP surfaces still load no host).

## Tests

- `crates/tools/tests/skills_hub_remote.rs`: loopback HTTP fixture + fake `HttpClient` tests for
  official/GitHub/ClawHub/skills.sh/URL plus Hermes index search/provider/cache stale fallback,
  well-known/LobeHub/browse.sh adapters, ClawHub owner enrichment, skills.sh detail security
  audits, scan provenance/cache/secrets metadata, bundle install trust policy (reserved-origin
  dangerous block), orphan/revision-skipping update checks, support-path extraction,
  cross-process ClawHub/LobeHub/browse.sh disk caches, injected-sleep ClawHub `Retry-After`
  owner/ZIP backoff, 401 PAT->`gh` fallback and fake GitHub App JWT/token exchange, and
  install/update `source_url` lock+audit provenance. `crates/tools/src/skills_hub/cache.rs`
  unit-tests TTL/stale/cross-instance cache behavior and `github_auth.rs` tests JWT/PKCS#1.
- `crates/tools/tests/plugins_host.rs`: `plugin_default_platforms_scope_toolsets_and_attach_helper_loads_skills`
  covers worker `default_platforms`, toolset union/everywhere filtering, shared attach helper
  tools+skills; `crates/gateway/src/api_server/mod.rs` and `crates/rpc/src/backend.rs` tests
  cover gateway/RPC turn preparation loading plugin skills and platform-scoped tools.
- `crates/cli/tests/skills_hub_remote.rs`: CLI loopback search/install/check/update/remote
  inspect/update skip-local-edits/--force and URL name handling through endpoint env overrides.
- `crates/tools/tests/skills_project_lock.rs`: dispatcher `write_file`/`patch`/V4A/record lock
  refusals and free-file allowance.
- Unit tests in `crates/config/src/skills.rs` (project root/trust/layout/precedence),
  `crates/tools/src/skills_list.rs` (project shadowing/quarantine/cache, root precedence/same-tier
  ambiguity/symlink confinement), `crates/tools/src/skills_tool.rs` (dedup + project cwd + plugin
  skill lookup/prefix/banner/stale, readiness/capture, template/inline-shell trust, per-session
  catalog cache, same-tier ambiguity), `skills_preprocessing.rs`, `skills_readiness.rs`,
  `skill_view_dedup.rs`, `skills_sync.rs` (rename relocation, category descriptions/orphan
  recovery/manifest provenance/ops guards), `skills_sync/{ops,optional}.rs`, `skills_guard.rs`
  (scan cache/secrets findings, markdown/docstring/provider/encoding/NUL/rule fixes),
  `skill_usage.rs` (lifecycle events/plugin rows, archive collision/recursive restore/pins),
  `skill_ledger.rs` (complete-package backup fill), `skills_hub/publish.rs` + `snapshot.rs`
  (fake-HTTP GitHub flow, validation, snapshot/tap parsing), `dispatcher.rs` (help guidance),
  `crates/cli/tests/{skills_hub_seam,skills_opt,skills_trust}.rs`,
  `crates/tools/tests/skills_hub_depth.rs` (parallel search/progress/browse/skills.sh cache plus
  depth-slice-3 index skip/fallback, timeout/budget, status aggregation, sitemap retries/gzip,
  stale search/detail cache and grouping parser tests), `crates/tools/tests/skills_hub_remote.rs`
  (GitHub rate-limit retry/clock/flag and tap-listing cache/grouping tests),
  `crates/cli/tests/skills_depth.rs` (config/browse/snapshot/publish CLI),
  `crates/cli/tests/skills_hub_remote.rs` (stale-index/generic install failure classification),
  `crates/cli/tests/skills_curator.rs` (purge TTL/dry-run/ledger/rollback, background flag
  async/synchronous output) and `crates/cli/tests/skills_trust.rs` (symlinked skill count/listing
  confinement). Slice-4 tests: `skills_hub_depth.rs` (ClawHub catalog budget/partial-cache and
  bounded owner workers, failure abort, fake-clock budget), `skills_readiness.rs`/
  `dispatcher.rs` (prompt capture persistence, project-cwd pinning, headless fail-closed),
  `config/skills.rs` (explicit-cwd notices), `rpc/backend.rs` (secret prompt bridge and
  `request.cwd` project skill pinning), `gateway/api_server/mod.rs` (project cwd tools),
  `cli/tests/chat_skills.rs` (untrusted `/skills list` notice), `cli/tests/skills_depth.rs`
  (config category flags), unit tests in `skills_config_cmd.rs`/`skills_hub_cmd.rs`
  (interactive checklist, publish credential prompt).
