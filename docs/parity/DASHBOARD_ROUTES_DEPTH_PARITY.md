# Dashboard web router/API depth parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{dashboard_ui,cron,git,analytics,config_env,logs,ops,profiles}.py`,
`hermes_cli/web_server_dashboard.py`, `hermes_cli/web_server_cron.py`, `hermes_cli/web_git.py`,
`hermes_cli/credential_lifecycle.py`, `cron/blueprint_catalog.py`,
`cron/scheduler_delivery.py`, and the related `tests/hermes_cli/*` suites.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/memory/model/provider routes or their tests.

## Implemented

### Themes, fonts, dashboard plugins and assets

- `themes_admin.rs`:
  - `GET /api/dashboard/themes` returns built-in names plus normalized user themes from
    `<profile>/dashboard-themes/*.yaml` and `<state-root>/dashboard-themes/*.yaml`;
  - normalization mirrors upstream `_normalise_theme_definition` (palette/colors shorthand and
    `{hex,alpha}` layers, typography/layout defaults, layout variants, color overrides, assets,
    component styles, 32 KiB customCSS cap); malformed/oversized files are skipped;
  - `PUT /api/dashboard/theme`, `GET/PUT /api/dashboard/font` persist through the
    comment-preserving `document::set_text` editor (unknown font ids coerce to `theme`).
- `plugins_admin.rs`:
  - `GET /api/dashboard/plugins` discovers `plugins/<dir>/dashboard/manifest.json` across
    profile/root user plugin roots and opt-in `HERMES_ENABLE_PROJECT_PLUGINS` project roots,
    filters unconsented/hidden entries, and strips internal fields;
  - `POST /api/dashboard/plugins/{name}/visibility` persists `dashboard.hidden_plugins`;
  - `GET /dashboard-plugins/@profile/{plugin}/{*path}` and
    `GET /dashboard-plugins/{plugin}/{*path}` serve only the browser-asset suffix allowlist
    (JS/MJS/CSS/JSON/HTML/images/fonts/maps) from consented plugins, canonicalize under the
    plugin's `dashboard/` directory, refuse traversal, and 404 Python/backend sources. The route
    is public through the gate (host guard still applies) so `<script>`/`<link>` tags work;
  - plugin hub adds `orphan_dashboard_plugins` and `dashboard_plugins_supported: true`; rescan
    adds `dashboard_count` while retaining the existing agent plugin `count`.

### Cron UI / blueprints / delivery targets

- `cron_admin.rs` / `cron_blueprints.rs`:
  - `GET /api/cron/jobs` (defaults to `profile=all`, aggregates/dedupes across local profiles with
    default-profile priority), `POST /api/cron/jobs`, `GET/PUT/DELETE /api/cron/jobs/{job_id}`,
    `POST /api/cron/jobs/{job_id}/{pause,resume,trigger,cancel}` and
    `GET /api/cron/jobs/{job_id}/runs`;
  - rows are annotated with `profile`/`profile_name`/`hermes_home`/`is_default_profile`; item
    routes honor the profile hint and locate the owning profile;
  - create/update validate repeat forms (`once`/`forever`/numeric strings/positive ints),
    prompt scanning, `scripts/` sandbox paths (must exist and stay under the profile scripts dir),
    no-agent/agent mode requirements, `context_from` job references, list-shaped `skills`/
    `enabled_toolsets`, the dashboard updatable-field allowlist, and the stored zero-tool
    allowlist guard; finished jobs refuse pause with 409;
  - `GET /api/cron/delivery-targets` merges `local`, gateway-configured/env-connected platforms
    with home-channel presence (`GatewaySettings` + profile/process env), and `bot_chat:<profile>`
    targets;
  - `GET /api/cron/blueprints` returns built-in form schema/prefill/schedule/command/appUrl for
    the curated catalog; `POST /api/cron/blueprints/instantiate` validates slots (`422` on
    fill/validation errors, `404` unknown) and creates the job through the same validated create
    path;
  - run history maps the durable `cron_claims`/`cron_outcomes`/executions ledger through
    `hermes_sqlite::cron_run_history` bounded by `limit` (1-100, default 20).

### Raw config and env credential lifecycle

- `config_admin.rs`:
  - `GET /api/config/raw` returns raw `config.yaml` + resolved path (`?profile=` sibling scope);
  - `PUT /api/config/raw` validates a YAML mapping, refuses administrator-managed keys, and
    atomically replaces the full document (preserving existing file mode/regular-file guard).
- `env.rs`:
  - `PUT /api/env` rotates matching literal `config.yaml` mirrors (`model.api_key`/`api`,
    `auxiliary.*.api_key`/`api`, `custom_providers` object/array entries,
    `providers.<id>.api_key`) and returns `config_updates`;
  - `DELETE /api/env` scrubs those mirrors and prunes env-seeded `auth.json` `credential_pool`
    entries (`source = env:<KEY>`) while preserving other sources, returning
    `config_scrubbed`, `pool_pruned` and `providers`.

### Profile-scoped logs, ops, analytics and fan-out

- `logs.rs`, `insights.rs`, `ops.rs`: read/action routes accept `?profile=<sibling>` through
  `scope::resolve_query` (unknown profiles answer 404 with the profile name); logs stay redacted,
  analytics read the selected profile's store with the existing structured `state_db_corrupt`
  503, and ops health/security/egress/checkpoints/actions target the selected profile root.
- `profiles_fanout.rs`:
  - `GET /api/profiles/sessions` fans out read-only `dashboard_list_sessions` across all local
    profiles (or one), supporting `limit` (0-500), `offset`, `min_messages`, `archived`,
    `order`, `source`/`sources`/`exclude_sources`, `full`, per-profile totals, bounded pinned
    backfill and per-profile `errors`/`storage`;
  - `GET /api/profiles/projects/tree` builds a bounded workspace/cwd-grouped project preview tree
    with `previewSessions`, counts/totals and `scoped_session_ids`.

### Git mutations with profile boundary guards

- `git.rs`: adds `POST /api/git/review/{stage,unstage,revert,commit,push}`,
  `POST /api/git/worktree/{add,remove}` and `POST /api/git/branch/switch` over direct,
  prompt-disabled git invocations. Commit identity is probed with `git var` and passed through
  the child env. Worktree add supports new local branches, `base` (with `--no-track` for
  `origin/*` bases), existing local branches (switching the main tree for the default branch),
  existing local/remote-tracking refs, and initializes plain folders with an empty root commit.
  Worktree remove only accepts registered non-main worktrees. `?profile=` guards refuse a
  mutation whose repository lies inside another profile's directory; ordinary workspace repos
  outside Hermes profile homes remain addressable.

## Tests

- `crates/gateway/src/api_server/dashboard/routes_tests.rs` (deterministic tempdir/loopback/git
  and SQLite fixtures):
  - themes/fonts/raw config/plugin discovery/visibility/asset allowlist+traversal/disabled
    consent/sibling profile scope;
  - env mirror rotation, delete scrub, auth-pool pruning and non-leakage;
  - cron CRUD/update validations/repeat forms/script sandbox/zero-tool allowlist/pause/resume/
    trigger/cancel/runs ledger/cross-profile list+owner lookup/delivery targets/blueprints;
  - git stage/unstage/revert/commit/branch switch/worktree add+remove/plain-folder init and
    profile-boundary refusal/allow;
  - profile-scoped logs/insights/analytics/models/ops health/security/egress/checkpoints/doctor,
    sibling theme write isolation, session fan-out filters and project preview tree.
- Module unit tests in `themes_admin.rs`, `plugins_admin.rs`, `cron_blueprints.rs` and
  `git.rs`.
- Existing dashboard tests remain green (including CLI gateway dashboard coverage).

## Gaps / bounded behavior

- Dashboard plugin Python backend loading, `/api/plugins/*` routes, remote catalog transport,
  agent-plugin install/enable/disable/update/update-all/remove mutations, auto-update state,
  plugin-provider persistence, `/ds-assets/`/`/fonts/` serving and bootstrap theme CSS injection
  remain unported. Plugin consent matching uses directory/plugin.yaml/dashboard spellings
  (shared-name owner resolution is simplified); plugin assets are read capped at 32 MiB.
- User theme YAML is read-only from disk (no create/delete route); theme/font writes cover
  `dashboard.theme`/`dashboard.font` only.
- Cron: remote scheduler-provider reconcile, plugin-contributed blueprints, live in-flight run
  cancellation (always reports no run in flight), waiting for the next scheduler tick on
  trigger, cron output-doc/session reconciliation beyond the claim/outcome/execution ledger,
  and dashboard gateway control-socket forwarding (the gateway API server still owns the real
  NAS-JWT `/api/cron/fire` handler) remain bounded gaps. The built-in blueprint catalog carries
  eight curated automations rather than every upstream entry.
- Config/env: raw editor does not broadcast approval-mode live session info; env delete does
  not clear provider model caches or set credential-source suppression markers, and env set
  does not run `load_pool()` materialization; raw YAML refuses managed keys instead of silently
  stripping them.
- Git: no managed file boundary policy, no `gh auth`/ship-info/PR-list/create-pr routes, no
  network fetch in worktree add (remote-tracking refs must already exist locally), and
  `git` filter discovery hardening remains simplified. Profile boundary guards protect Hermes
  profile homes, not arbitrary filesystem paths.
- Profile fan-out: sidebar endpoint/caching/singleflight, PR transcript scanning, declared
  `projects.db` metadata and repo/lane grouping in the project tree, and isolated-profile
  advertising filters remain gaps.
- Files/uploads, audio, messaging, transfer, webapp/relay, MCP OAuth, curator, learning graph,
  UI preferences and SSH ownership routes remain partly outside this depth slice; slice 2 ports
  browser uploads, audio/voice REST, messaging platforms/onboarding seams, transfer/backup chunks,
  Web Access, portal/cloud, learning graph and gateway connections as bounded slices in
  `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE2_PARITY.md`.
