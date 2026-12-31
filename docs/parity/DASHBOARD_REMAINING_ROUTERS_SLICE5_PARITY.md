# Dashboard remaining web routers — slice 5 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_server_dashboard.py`, `hermes_cli/web_server_static_assets.py`,
`hermes_cli/web_routers/{cron,ops,memory_providers,tools,models,config_env,profiles}.py`,
`hermes_cli/memory_oauth.py` and `plugins/{image_gen,video_gen}/*` catalogs.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests. Every
route sits behind the existing dashboard auth/host gate; static asset prefixes are public like
upstream but keep the host guard. Deterministic loopback/tempdir tests live in
`crates/gateway/src/api_server/dashboard/slice5_tests.rs` (no network, no sleeps).

## Implemented

### Static dashboard assets, theme bootstrap and SPA/API fallback (`static_admin.rs`, `themes_admin.rs`, `mod.rs`)

- `GET /fonts/{*path}`, `GET /fonts-terminal/{*path}` and `GET /ds-assets/{*path}` serve browser
  assets from the configured web dist roots (test/embedder override on `DashboardState`, then
  `HERMES_WEB_DIST`, then the machine state root's `web/dist`, `web`, `web/public`, then the
  checkout's `web/dist`/`web/public`). Canonical root containment blocks traversal/symlinks,
  paths are normalized/percent-decoded with `..`/absolute/backslash/NUL refusal, only the
  browser-asset MIME allowlist is served (fonts/CSS/JS/images/JSON/maps), misses answer JSON
  `{"error":"not found"}` 404 never the SPA shell, and responses carry `Cache-Control:
  no-store, no-cache, must-revalidate`.
- `GET /` injects `<style id="hermes-theme-bootstrap">` into `<head>` when
  `dashboard.theme` names a discovered user YAML theme, with `--background-base`,
  `--midground-base`, `--theme-font-sans`, `--theme-base-size` variables and `html,body` rules
  (`</` escaped). Built-in themes or missing theme files leave the embedded page unchanged.
- Router fallback: unmatched `/api` / `/api/*` paths answer JSON 404
  `{"detail":"No such API endpoint: /<path>"}`, missing static-asset prefixes answer JSON 404,
  non-GET/HEAD unknown routes answer 405 JSON, and other authenticated GET/HEAD paths return
  the embedded dashboard shell (upstream SPA client-route fallback; unauthenticated page
  requests keep the existing login redirect).
- Public-path allowlist adds `/fonts/`, `/fonts-terminal/` and `/ds-assets/` (still host-guarded).

### Cron live cancellation and run-history reconciliation (`cron_admin.rs`, `crates/sqlite/src/cron_history.rs`)

- `POST /api/cron/jobs/{job_id}/cancel` resolves the owning profile/job and atomically releases
  its durable `cron_claims` row via `hermes_sqlite::cancel_cron_run`, recording a terminal
  `cancelled` outcome plus `cron_cancellations` reason `cancelled on request (Stop)`. It answers
  `{success, cancelled, execution_id:"cron-<token>", status:"running", pid:null, detail,
  job_id}` when a run was claimed and `cancelled:false` when nothing is in flight; it never
  creates a store or claim tables.
- `GET /api/cron/jobs/{job_id}/runs` merges the existing claims/outcomes/cancellations/executions
  ledger rows with `source="cron_output"` output-doc rows (`cron/output/<job_id>/*.md`, filename
  timestamp/mtime, whitespace-collapsed 180-char preview, `cron_output:<job>:<stem>` ids) and
  richer `source="cron"` session rows (legacy `cron_<job_id>_*` ids, tokens/model/cwd/title/
  preview, `is_active`, `scheduler_owned`, `cron_job_id`). Docs matching a session span
  (±300 s) fold into the session; ledger claims matching a session timestamp are folded; rows
  sort newest-first and truncate to `limit` (1-100, default 20).

### Memory route profile scoping (`memory.rs`)

- `GET /api/memory`, `PUT /api/memory/provider`, `POST /api/memory/reset`,
  `GET/PUT /api/memory/providers/{name}/config`, `POST /api/memory/providers/{name}/setup`,
  `GET .../oauth/status` and `POST .../oauth/start` accept `?profile=<sibling>` through the
  shared scope resolver (invalid 400, unknown 404), reading/writing the selected profile's
  config, memory files, plugins and OAuth seam root.

### Media model catalogs (`crates/tools/src/media_model_catalog.rs`, `tools_admin.rs`, `post_setup.rs`)

- New built-in catalog tables mirror the upstream plugin picker rows for `image_gen`
  (`fal` 11 models, `openai` 3 GPT Image 2 tiers, `krea` 4 models) and `video_gen`
  (`fal` 9 families, `xai` 2 Grok Imagine models, `openrouter` fallback catalog), with
  id/display/speed/strengths/price rows and defaults.
- `GET /api/tools/toolsets/{name}/models?provider=&profile=` resolves the active or named
  provider row for the scoped profile and returns `{name, has_models, provider, plugin, models,
  current, default}` (non-catalog toolsets keep the no-models shape; configured `current` falls
  back to default when not in the catalog).
- `PUT /api/tools/toolsets/{name}/model` validates the backend/catalog/model and persists
  `<section>.model` through the comment-preserving config writer under the state write lock,
  returning `{ok, name, provider, plugin, model}`; unknown toolset/backend/model answer 400.
- Toolset provider config adds the `Krea` image row (`image_gen.provider=krea`,
  `KREA_API_KEY`).

### Profile describe-auto seam and export `extra_files` (`profiles_extras.rs`, `profiles_admin.rs`, `profile_transfer.rs`)

- Injectable `ProfileDescriber` seam on `DashboardState`; default reports the bounded auxiliary
  LLM unavailable failure. `POST /api/profiles/{name}/describe-auto` validates `overwrite`,
  preserves an existing user-authored description unless `overwrite=true`, calls the describer
  off-loop, persists successful descriptions through the comment-preserving profile meta writer
  with `description_auto: true` (trimmed/280 chars), and leaves metadata untouched on failures.
- `POST /api/profiles/{name}/export` accepts `extra_files` (`{relative_path: text}`; non-object
  or non-string values 400), validated as safe relative POSIX paths (NUL/backslash/absolute/
  `.`/`..`/dir collision refused) and written into the archive copy through
  `profile_transfer::export_profile_with_extra` before secret scrubbing.
- `POST /api/profiles/{name}/open-terminal` seam unchanged.

### Model / custom-endpoint profile scoping (`models_admin.rs`, `custom_providers_admin.rs`)

- `GET /api/model/info`, `/api/model/options` (`/api/providers`/`/api/models`),
  `/api/model/recommended-default`, `/api/model/auxiliary`, `GET/PUT /api/model/moa` and
  `POST /api/model/set` accept `?profile=<sibling>` (and body `profile` on write routes),
  scoping config reads, model catalog probes, custom providers and writes to that profile;
  unknown profiles answer the scope 404.
- `GET/POST /api/providers/custom-endpoints`, `POST .../{id}/activate` and `DELETE .../{id}`
  accept `?profile=<sibling>` (and body `profile` on upsert), scoping config/env writes and
  response payloads; `/custom-endpoints/validate` and `/api/providers/validate` remain stateless
  probes.

## Tests

`slice5_tests.rs` loopback tests: static fonts/terminal-fonts/ds-assets MIME/containment/missing
404s, user-theme bootstrap injection + built-in suppression, SPA client route vs unknown API
404; memory sibling status/reset/OAuth seam root + unknown profile; describe-auto
preservation/success/failure metadata and export extra_files redaction/import/traversal reject;
cron claim cancel outcome/reason/idempotence and output-doc + cron-session run reconciliation;
media model catalog rows/default/current/selection/provider scope/Krea row; model info/
auxiliary/moa and custom-endpoint/set/delete profile scoping. Module tests cover the media
catalog tables. Existing dashboard/admin/slice 2-4/runtime-depth2/CLI dashboard tests remain
unchanged and green.

## Gaps / bounded behavior

- Static assets are read from host web-dist roots; the embedded dashboard remains self-contained
  (no React bundle serving, CSS prefix rewriting, Webapp preview asset mounts or headless token
  page). Client-route fallback always returns the embedded shell (unknown paths are not served
  from a host `index.html`).
- Theme bootstrap covers palette background/midground + font family/base size only (no asset
  URL variables or runtime theme switching; user theme files remain read-only).
- Cron output-doc reconciliation is bounded (filename/mtime timestamps, no execution-ledger
  per-attempt doc pairing or unified-runtime `cron_job_id` metadata column; live cancellation
  releases the durable claim and records the reason but this process does not interrupt an
  external scheduler child directly). Remote scheduler-provider reconcile and plugin-contributed
  blueprints remain gaps.
- Media catalogs cover native built-in plugins only (no Python plugin-registered providers,
  managed Nous union rows, live OpenRouter/DeepInfra catalogs or imagegen/video_gen plugin
  loading); catalog metadata for newer FAL GPT Image rows is simplified.
- Memory provider profile scoping covers the route root selection; Python provider module
  execution/OAuth flow runtime remains the existing fail-closed seam.
- Profile `describe-auto` default still fails without an injected describer (no auxiliary LLM
  client); wrapper alias creation on import/rename and model-cache clearing remain gaps.
