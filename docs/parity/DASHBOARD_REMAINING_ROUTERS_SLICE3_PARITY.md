# Dashboard remaining web routers — slice 3 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{ops,actions,dashboard_ui,files,tools,profiles,status}.py`,
`hermes_cli/continuity` (`gateway/drain_control.py`), `hermes_cli/web_server_idle_proof.py`,
`hermes_cli/backend_retirement.py`, `hermes_cli/plugins_auto_update.py` and
`hermes_cli/web_routers/profiles.py` (`open-terminal`, transcript PR scan).

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests. Every
route sits behind the existing dashboard auth/CSRF/host gate; unknown `?profile=` values use the
shared scope 400/404 mapping. New seams live on `DashboardState` and default to bounded real
behavior or explicit refusals.

## Implemented routes and modules

### Gateway lifecycle and drain (`gateway_control_admin.rs`, `continuity.rs`)

- `POST /api/gateway/start`, `POST /api/gateway/stop` (`?profile=`, `?interrupt=true`) and
  `POST /api/gateway/restart` (`?profile=`) validate the optional sibling profile, call the
  injectable `GatewayActionLauncher` (restart uses the existing shared
  `webhooks::GatewayRestartLauncher`), return upstream `{ok, pid, name}` on success, `409` for
  launcher refusals/busy states and `500` with a redacted error on failure. The production
  launcher spawns the current executable's `gateway <verb>` detached (adding `--interrupt` for
  stop/restart); tests inject a recorder. Live-session/multiplexer refusals stay owned by the
  spawned CLI child rather than being duplicated here.
- `POST /api/gateway/drain` accepts `{"action":"drain"|"cancel"}` (default `drain`), writes the
  atomic `0600` `.drain_request.json` marker through `continuity::write_drain_request` with
  `requested_at`/`principal`/`epoch`/`suppress_notification`, returns upstream
  `{ok, action, requested_at, draining, suppress_notification}` or
  `{ok, action:"cancel", was_draining}`, and maps unknown actions to `400`. Stale-marker rules
  remain shared with the gateway drain watcher (`continuity::drain_requested`).
- Drain/start/stop/restart actions append bounded `gateway_drain` / `gateway_control` audit
  entries to `logs/dashboard-auth.log`.

### Idle proof and retirement fence (`health_admin.rs`)

- `GET /api/health/idle` and `POST /api/health/retirement` port the upstream lifecycle routes.
  Because this dashboard listener is mounted on the gateway API server, the default
  `LifecycleController` answers `{ok:true, idle:false, reason:"gateway_owns_lifecycle"}` for
  idle and `{ok:false, idle:false, reason:"gateway_owns_lifecycle"}` for retirement before body
  parsing, matching upstream's gateway-listener refusal and never taking the fence.
- `RetirementFence` implements the 30-second prepare token / commit / cancel protocol and an
  injectable standalone controller can be supplied for tests/embedders; the standalone route
  path validates the JSON body, `action` values and non-empty commit/cancel tokens.

### Ops import and import upload (`import_admin.rs`)

- `POST /api/ops/import` validates the JSON body (`archive` required, regular-file check,
  `404 Archive not found: ...`), profile scopes `?profile=`, and calls an injectable
  `ImportRunner` seam. `POST /api/ops/import-upload` parses bounded multipart (`file` +
  optional `force`), enforces the 100 MiB archive cap, stages a safe
  `dashboard-import-<UTC-stamp>-<8hex>-<safe-name>.zip` under `<profile>/backups/` with
  `0600` create-new semantics, validates the ZIP local header/EOCD, removes invalid uploads and
  calls the same seam with `force`/`keep_host=false`.
- The default seam returns `501` (the CLI import pipeline is not embedded) and cleans a staged
  upload on refusal; tests inject a fake returning a pid and assert the upstream
  `{ok, pid, name:"import", archive, uploaded_bytes}` shape.

### Files download and local media (`files_admin.rs`)

- `GET`/`HEAD /api/fs/download` serves a workspace file as an attachment using the shared
  profile-scoped path resolution, sensitive-file denial, regular-file check and 128 MiB cap;
  returns MIME/Content-Disposition/Content-Length headers with an empty HEAD body.
- `GET /api/media` returns `{"data_url": "data:<mime>;base64,..."}` for image-extension files
  only, canonicalized inside the profile's `images/`, `screenshots/` or `cache/` roots, with
  the 25 MiB cap.

### Profile open-terminal and session PR scan (`profiles_extras.rs`, `profiles_fanout.rs`, `hermes-sqlite`)

- `POST /api/profiles/{name}/open-terminal` resolves the profile, computes `hermes setup` /
  `<name> setup`, and calls the injectable `ProfileTerminalLauncher` seam (default explicit
  `501`; tests inject a recorder). Narrow `profiles_extras.rs` extension.
- `POST /api/profiles/sessions/pull-requests` accepts `{"ids":[...]}` (deduped, first 2000,
  empty ids short-circuit), scans all local profiles or `?profile=` through the new read-only
  `hermes_sqlite::find_pr_url_hits` bounded-chunk query (modern `payload` and legacy
  `role/content` schemas), and maps whole-output `gh pr create` URLs to
  `{"pull_requests":{id:{number,url}},"scanned":[...]}` oldest-first so a later replacement PR
  wins.

### Dashboard plugin auto-update and provider config (`plugins_admin.rs`)

- `GET/PUT /api/dashboard/plugins/auto-update` reads/writes `plugins.auto_apply`
  comment-preservingly, reports `{auto_apply, check_hours}` (`plugins.auto_update_check_hours`
  default 24), clears `<profile>/plugin-update-checks/last-run` when enabled, refuses managed
  installs (`400` with the upstream package-manager message), and honors `?profile=`.
- `PUT /api/dashboard/plugin-providers` persists `context.engine` and `memory.provider` under
  the shared state-write lock (`?profile=` scoped), normalizes core memory-provider sentinels
  to `""`, validates custom provider names/readiness against the target profile, and preserves
  comments/unrelated keys.

### Tools computer-use permission grant (`browser_admin.rs`, `actions.rs`)

- `POST /api/tools/computer-use/permissions/grant` (`?profile=`) refuses non-macOS hosts `400`,
  validates the profile, calls the injectable `ComputerUseGrantLauncher` seam (production
  spawns `computer-use permissions grant` detached; tests inject a fake), audits success and
  returns `{ok, pid, name:"computer-use-grant", profile}`. `computer-use-grant` is now a known
  action name for `GET /api/actions/{name}/status`.

## Tests

- `crates/gateway/src/api_server/dashboard/slice3_tests.rs` (deterministic tempdir/loopback/fake
  seams, no sleeps):
  - gateway start/stop/restart launcher calls, profile scoping, unknown profile, drain invalid
    action, marker payload/mode, cancel idempotence, sibling-scoped drain;
  - gateway-listener idle/retirement refusal (including malformed body), injected standalone
    lifecycle permit/cancel/commit/token validation;
  - ops import validation/404/400, default 501 refusal, fake runner success and staged
    import-upload zip validation/0600 name/cap/cleanup;
  - open-terminal default 501/injected success/404/auth, PR scan across profiles, later-PR
    wins, assistant prose ignored, scoped/empty/invalid body cases;
  - fs download content/disposition/HEAD/sensitive/404/profile scope and media data URL,
    root confinement, extension rejection, auth;
  - plugin auto-update default/config writes/marker clear/managed refusal/profile scope and
    plugin-providers context/memory writes, comment preservation, unknown provider refusal;
  - computer-use permission grant macOS success/auth/unknown profile (or non-macOS refusal).
- Existing dashboard, admin, admin-routers, session, chat-runtime, model/provider, themes/
  plugins, cron, git, profile, ops, MCP, memory, vault and slice 2 suites remain untouched and
  green.

## Gaps / bounded behavior

- Gateway lifecycle routes do not implement multiplexer/standalone refusal messages or live
  session previews before spawning; the spawned CLI child owns those checks. `/api/gateway/
  migrate*` and `/api/hermes/update*` are now ported in
  `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md`; `/api/gateway/drain` status polling via
  `/api/status` gateway state and `/api/actions/{name}/status` tailing for lifecycle actions
  remain unported; the restart route uses the existing restart launcher rather than the
  upstream in-flight/cooldown reuse cache.
- Standalone `hermes serve` is not a separate listener in this port; idle/retirement defaults
  to gateway-owned refusal. The fence has no admission counter/work gate and no cross-process
  retirement ownership.
- Import/import-upload and open-terminal are bounded seams: the CLI import/terminal launch
  pipeline is not embedded, the import-upload parser buffers one multipart body up to 100 MiB
  instead of streaming, and import upload success does not emit upstream `/api/actions/import/
  status` undo-point sections.
- `/api/fs/download` has no SSH workspace, file-ticket, session-workspace or live-SQLite
  connection handling; `/api/media/proxy` (allowlisted CDN fetch/redirect) and managed-root
  `/api/files/*` routes (list/read/ticket/download/stream/upload/upload-stream/mkdir/delete)
  remain unported. `/api/fs/download` does not implement conditional 304 caching.
- Pull-request transcript scanning reads stored message payloads row-by-row per requested id
  (bounded to 2000 ids and 900 bind variables per chunk); it does not scan compressed/archived
  stores beyond the profile session database or surface per-profile scan errors.
- Plugin agent install/update-all/enable/disable/update/delete/activate mutations and
  `/api/dashboard/plugin-providers` context-engine discovery remain unported; only the
  auto-update switch and provider persistence routes are added here. Context engines are not
  validated against a catalog.
- Computer-use permission grant returns immediately with the spawned pid; it does not track
  action logs/output in `/api/actions/computer-use-grant/status`. Local models, backend
  migration, Webapp window/display tickets, Git `gh` flows, media proxy, managed-root files
  and remaining admin action routes remain outside this slice.
