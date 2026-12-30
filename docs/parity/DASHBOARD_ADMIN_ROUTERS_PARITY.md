# Dashboard admin routers depth parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{ui_preferences,shared_metrics,delegation,desktop_plugins,files,mcp,tools,ops,status}.py`,
`hermes_cli/ui_preferences.py`, `hermes_cli/desktop_plugin_halves.py`,
`hermes_cli/desktop_plugin_install.py`, `hermes_cli/mcp_catalog.py`,
`hermes_cli/observability/shared_metrics_consent.py`, `agent/delegation_backends.py`,
`agent/delegation_registry.py`, `agent/shell_hooks.py` and the related
`tests/hermes_cli/*` suites.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing the existing auth/CSRF/host-guard/
OIDC/WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests.
Every route below sits behind the existing dashboard auth gate and host guard; `?profile=` (or the
route's body `profile` field where upstream defines one) resolves the served profile or an existing
sibling profile through `scope::resolve_query` / `scope::resolve_requested`.

## Implemented routes and modules

### Machine-level UI preferences and desktop plugins

- `ui_preferences.rs`:
  - `GET /api/ui-preferences` and `PATCH /api/ui-preferences` operate on the machine-level
    `<state-root>/ui-preferences.json` store (never a profile home), accepting only
    `hermes.desktop.*`, `hermes-desktop-*` and `hermes-onboarding-*` keys with upstream's
    256-char key / 256 KiB value / 512 key / 2 MiB total limits.
  - Per-key merge (`null` deletes), `seed: true` add-only writes, revision/generation tracking,
    `<store>.lock` directory lock with stale recovery (`503` busy), corrupt-store backup to
    `.corrupt-<ms>`, and 0600 atomic replacement.
- `desktop_plugins.rs`:
  - `GET /api/desktop-plugins/root` reconciles unified package `desktop/` halves from the root and
    local profiles into `<root>/desktop-plugins` and returns the canonical root;
  - `POST /api/desktop-plugins/reconcile` returns `{touched, refused}` from the bounded
    materialize/prune pass (symlinked trees refused, 64 MiB tree cap, first-home-wins,
    marker-less user plugins preserved, staging rename publication);
  - `GET /api/desktop-plugins/list?path=` and `GET /api/desktop-plugins/read?path=` implement
    lexical in-root containment (`..`/outside paths 404), sorted folder entries, and the
    loader-readable file allowlist (`plugin.js`, `.hermes-package.json`, `.hermes-origin.json`)
    capped at 16 MiB with no symlinked final file, UTF-8 BOM stripping and sensitive-path denial.

### Safe filesystem browser/editor and clipboard image upload

- `fs_safety.rs` (shared by files and desktop plugins): credential basename/component denylist
  (`.env*`, `auth.json`, `config.yaml`, `.ssh`, `.aws`, `.gnupg`, `.kube`, `.config/gh`, `.docker`,
  netrc/key files, ...), `file:` URL decoding with encoded-separator refusal, `~` expansion,
  lexical path normalization and binary detection.
- `files_admin.rs`:
  - `GET /api/fs/list` — directory listing with hidden/cache dirs and sensitive entries filtered,
    directories first then case-insensitive name, errno-style `{entries: [], error}` results;
  - `GET /api/fs/read-text` — regular-file only, 64 MiB source / 512 KiB preview cap, binary flag,
    language/MIME by requested alias extension, 403 sensitive-file denial and `file:` URL support;
  - `POST /api/fs/write-text` — 8 MiB cap, existing-parent check, regular-file only, sensitive
    target denial, atomic sibling-temp write preserving existing Unix mode;
  - `GET /api/fs/read-data-url` — 16 MiB cap, base64 data URL with MIME from preview path;
  - `GET /api/fs/git-root` — bounded parent walk for `.git`;
  - `GET /api/fs/default-cwd` — profile `terminal.cwd` (non-placeholder existing dir) else home,
    plus branch from `.git/HEAD` (worktree `gitdir:` files supported, no subprocess);
  - `POST /api/chat/image-upload` — data-URL image validation (`image/*`, 25 MiB cap, PNG/JPEG/
    GIF/WebP/BMP magic-byte extension), safe filename/stem, timestamped 0600 file in the profile's
    legacy-populated `image_cache/` or `cache/images/`, `?profile=` sibling scope.

### MCP server management, probe seam and catalog

- `mcp_admin.rs` (plus the `DashboardState::mcp_probe` injectable seam):
  - `GET /api/mcp/servers` returns sorted upstream-shaped summaries (`name`, `transport`, `url`,
    `command`, `args`, masked `env`, derived `auth`, `enabled`, `tools`, `source`, `plugin`);
  - `POST /api/mcp/servers` validates one-of URL/command, auth modes (`none`/`header`/`oauth`),
    bearer-token rules, stdio-only args/env, suspicious-config screen and saves through
    `hermes_tools::mcp::manage` (bearer tokens live in the profile `.env` as `${VAR}`);
  - `PUT /api/mcp/servers` replaces the whole map atomically with per-entry validation;
  - `DELETE /api/mcp/servers/{name}` and `PUT /api/mcp/servers/{name}/enabled`;
  - `POST /api/mcp/servers/{name}/test` uses the injectable `McpProbe` seam (default real
    connect/list/disconnect probe), requires a cached token for `auth: oauth` servers, returns
    dashboard tool rows with optional `schema_chars` and redacts probe failures;
  - `GET /api/mcp/catalog` returns curated catalog entries annotated with installed/enabled state
    plus parse diagnostics; `POST /api/mcp/catalog/install` validates declared env keys, saves
    secret values to `.env`, inlines non-secret values into the config block, applies manifest
    include/exclude/default tool filters (probe seam aware) and writes `mcp_servers.<name>`.
    Git-bootstrap manifests are refused with `501` (the pinned catalog contains none).

### Delegation routing, shared-metrics consent and toolset configuration

- `shared_metrics.rs`: `GET/PUT /api/shared-metrics/consent` reads/writes raw
  `telemetry.shared_metrics.{enabled,send,offer_version}` keys through `document::set_text`
  (comments preserved), implements the `offer_version: 2` legacy "No thanks" re-ask rule and the
  managed-install `managed` marker/read-only write behavior.
- `delegation_admin.rs`: `GET /api/delegation/routing`, `PUT /api/delegation/backend`,
  `PUT /api/delegation/backends/model_map`, `PUT /api/delegation/backends/profile_routes` —
  native `default` backend list with blocked-reason projection for plugin backends, managed-install
  409 refusal, wholesale block replacement, route validation (name/description/model/provider,
  reasoning effort, service tier, fallback providers, duplicate names, defaults), redacted
  `api_key` previews with stored-key round-trip and preserved untouched route fields, and existing
  profile-name validation for profile routes.
- `tools_admin.rs` (extension):
  - `GET /api/tools/toolsets/{name}/config` — provider matrix from `hermes_tools::post_setup`
    categories with env-var is-set state, active provider and bounded readiness status;
  - `PUT /api/tools/toolsets/{name}/provider` — applies the provider row's config pairs (or
    `web.search_backend`/`web.extract_backend` for capability selection), managed-key refusal;
  - `PUT /api/tools/toolsets/{name}/env` — allowlisted env keys only, trims values, blank skips,
    writes the profile `.env` through `env_file::set_env_value`, returns `is_set`;
  - `GET /api/tools/toolsets/{name}/models` returns the no-catalog shape;
  - `PUT /api/tools/toolsets/{name}/model` validates scope/model and reports the bounded
    no-model-catalog / no-active-backend refusals;
  - `POST /api/tools/toolsets/{name}/post-setup` validates the toolset and post-setup allowlist,
    runs the bounded `run_post_setup` check/hint hook inline with process-env lookup, records the
    output in the dashboard action store (`tools-post-setup`) and returns its outcome.

### Ops credential pool, shell hooks, curator and host identity

- `credentials_pool.rs`:
  - `GET /api/credentials/pool` lists redacted entries per stored provider from `auth.json`
    (1-based index, id/label/auth/source/priority/status/request count/masked preview/has_refresh);
  - `POST /api/credentials/pool` appends a manual API-key entry through
    `hermes_providers::pool::Pool::add` with provider-derived base URL and lifts suppressed
    sources for non-custom providers;
  - `DELETE /api/credentials/pool/{provider}/{index}` removes by 1-based index and records source
    suppression for non-manual entries so seeders cannot resurrect them (`cleaned`/`hints` empty;
    external source file cleanup is a documented gap).
- `hooks_admin.rs`: `GET/POST/DELETE /api/ops/hooks` list parsed shell hooks with allowlist
  consent (`shell-hooks-allowlist.json`), `approved_at` and executable status plus sorted
  `valid_events`; create validates event/command/matcher/timeout, writes `hooks.<event>` through
  the comment-preserving editor and optionally records consent; delete removes the matching config
  entry (pruning empty event/hooks blocks) and revokes every allowlist entry for that command.
- `status_admin.rs`: `GET /api/curator` (profile-scoped config thresholds + state `last_run_at`),
  `PUT /api/curator/paused`, `POST /api/curator/run` (bounded inline curator review recorded in
  the action store as `curator-run`), and `GET /api/host/identity`
  (`{ok, protocolVersion, pid, role: "serve", servesSpa: true}`).

## Tests

- `crates/gateway/src/api_server/dashboard/admin_routers_tests.rs` (deterministic
  tempdir/loopback/fake-probe fixtures):
  - auth-gate checks on the new routes, UI-preferences validation/seed/delete/revision/0600 mode,
    shared-metrics profile scope/comment preservation/re-ask, delegation routing/redaction/
    round-trip/profile isolation/managed refusal;
  - desktop-plugin reconcile/list/read/traversal, fs list/read/write/data-url/git-root/default-cwd
    (sensitive denial, hidden filtering, atomic writes), clipboard image validation/scope/naming;
  - MCP create/list/summary redaction/config-env split, replace atomicity, enabled/delete, fake
    probe success/failure/OAuth-required, catalog browse/unknown install, profile isolation;
  - credential-pool list/add/unsuppress/remove/suppress/bounds/scope, shell-hook create/approve/
    list/delete/revoke/validation/scope, curator status/pause/run/action status, host identity;
  - toolset config/provider/capability/env/models/model refusal/post-setup/action status/scope.
- Module unit tests in `ui_preferences.rs`, `shared_metrics.rs`, `delegation_admin.rs`,
  `desktop_plugins.rs`, `fs_safety.rs`, `files_admin.rs`, `mcp_admin.rs`, `credentials_pool.rs`,
  `hooks_admin.rs`, `status_admin.rs`.
- Existing dashboard and CLI `gateway_dashboard*.rs` tests remain green.

## Gaps / bounded behavior

- Files: managed-root `/api/files*` routes, `/api/files/ticket`, `/api/fs/download`, `/api/fs/stream`,
  `/api/media`/proxy, chat image metadata stores, SSH workspaces, Docker/session sandbox path
  translation, ticket-bound downloads, file locks/SQLite offline serving and `/api/chat/file-upload`
  multipart staging remain unported. Sensitive-path denial is component-based and uses a curated
  denylist rather than the full Python home-store resolver; `/api/fs/read-data-url` omits the
  ETag/304 validator.
- Desktop plugins: remote plugin catalog/git installation, symlink-following within a package
  tree, Windows junction distinctions and linked-dev-checkout byte-compare are bounded/simplified;
  standalone install-origin writing and Electron's exact staging marker field set are not exposed.
- MCP: plugin-provided server conflict checks, catalog git-bootstrap background actions, cache/
  quarantine sidecar handling beyond `TokenStorage` status, and catalog probe `default_excluded`
  edge cases are simplified. The probe seam defaults to the real bounded MCP probe; tests inject a
  fake.
- Credential pool: external removal steps (env/OAuth/provider file cleanup) are not performed;
  removed non-manual sources are only suppressed in `auth.json` and the response reports empty
  `cleaned`/`hints`.
- Hooks: allowlist updates use the process write lock plus atomic private JSON rather than the
  upstream cross-process file lock; running/testing hooks is exposed by the CLI, not these routes.
  The upstream `destructive_profile` multiplex refusal is not enforced on this single-listener
  surface; `?profile=` still selects a valid sibling profile.
- Curator run executes one bounded review inline rather than spawning a background CLI action; the
  action status route reflects the inline outcome. Learning graph/mutations, portal/cloud agents,
  idle-proof/retirement fences, SSH ownership and system stats remain unported.
- Tools: full upstream provider catalog rows (managed Nous subscription rows, plugin provider
  rows, web capability metadata), image/video model catalogs and `PUT .../model` selection,
  computer-use permission grants, and background CLI post-setup process control remain gaps.
  Post-setup runs the bounded hook inline and records `tools-post-setup` in the action store.
- Delegation: only the native `default` backend is registered; plugin-provided backends and their
  `route_keys` declarations are not discovered, and `route_overrides` beyond the core route keys
  are preserved only when round-tripped untouched.
- Gateway connections/OAuth/SSH reach, actions/backend migration/transfer, webapp/relay/access,
  local models, audio, messaging onboarding/relay, skills hub REST, ops backup/import/checkpoint
  prune and pairing routes remain unported from this slice.
