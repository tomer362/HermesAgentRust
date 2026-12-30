# Dashboard remaining web routers — slice 4 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{git,dashboard_ui,files}.py`, `hermes_cli/web_git.py`,
`hermes_cli/web_server_files.py`, `hermes_cli/web_server_file_tickets.py` and their related
`tests/hermes_cli/*` suites.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests. Every
route sits behind the existing dashboard auth/host gate; new seams live on `DashboardState` and
default to bounded real behavior with deterministic tests injecting fakes. No network or sleeps are
used by tests.

## Implemented routes and modules

### Git `gh` auth, ship-info and PR flows (`git.rs`)

- Injectable `GhRunner` seam (production runs the local `gh` CLI with `GH_PROMPT_DISABLED=1`,
  non-interactive git env and no shell; tests inject a fake). `DashboardState::gh_runner` /
  `set_gh_runner` expose it.
- `GET /api/git/gh-auth?refresh=` returns `{available, authenticated}` (`gh auth status` exit 0,
  `available:false` when `gh` is not on `PATH`), cached process-wide for 5 minutes; `refresh=1`
  bypasses the cache.
- `GET /api/git/review/ship-info?path=` returns `{ghReady, pr}` (`pr` is
  `{url, state, number}` for the current branch or `null`; `ghReady:false` for missing `gh`,
  unauthenticated `gh`, or a non-directory path).
- `POST /api/git/review/pr-list` accepts `{path, branches, numbers}` (deduped, capped at 300 each,
  aliases `b0..`/`n0..`, 50 per GraphQL call), resolves `owner/name` via
  `gh repo view --json nameWithOwner -q .nameWithOwner`, filters cross-repository branch nodes,
  lowercases state, and answers `{ghReady, prs:[{branch,draft,number,state,title,url}]}`;
  invalid payloads answer 400.
- `POST /api/git/review/create-pr` performs a best-effort push then `gh pr create --fill`,
  returning `{url}` or a 400 `gh pr create failed: <bounded stderr tail>`; profile boundary guards
  apply as with the other git mutations.

### Managed-root files, tickets and media proxy (`managed_files_admin.rs`)

- Policy: `HERMES_DASHBOARD_FILES_ROOT` (or `/opt/data` when the Hermes root is `/opt/data`) locks
  the managed root; otherwise the user home is the default with `can_change_path:true`. Tests inject
  a tempdir root through `DashboardState::set_managed_files_root`.
- Canonical path containment (`..` refusal, missing-write parent resolution, locked-root 403),
  sensitive basename/credential-directory denial shared with `fs_safety` (`.env*`, `auth.json`,
  `config.yaml`, `.ssh`, `mcp-tokens`, ...), broken-symlink placeholders, directory listings with
  `parent`, `root`, `locked_root`, `can_change_path`, and 100 MiB file cap:
  - `GET /api/files?path=` — sorted directory listing (directories first, sensitive entries hidden);
  - `GET /api/files/read?path=` — base64 `data_url` payload with name/path/size/mime metadata;
  - `POST /api/files/upload` — JSON data-URL upload (overwrite flag, sensitive denial);
  - `POST /api/files/upload-stream` — multipart `file` + `path` (+ `overwrite`) with bounded body;
  - `POST /api/files/mkdir` — create directory (file conflict 409);
  - `DELETE /api/files` — delete file/directory (recursive flag, locked-root/filesystem-root
    refusal, non-empty directory 409);
  - `GET /api/files/download?path=` — attachment download (inline media subresource with
    `Sec-Fetch-Dest: audio|video`, Range support, 415 on non-media inline);
  - `GET`/`HEAD /api/files/stream?path=` — Range-aware inline audio/video stream (`Accept-Ranges`,
    `Content-Range`, 206/416, `nosniff`, media-extension allowlist).
- Browser file tickets: `POST /api/files/ticket` with `{route:"download"|"stream", path, profile?,
  session_id?}` mints an in-memory `Cache-Control:no-store` token bound to the exact route + query
  pairs (profile/session validated, stream target readable, download target regular/non-sensitive).
  Download tickets live 60 s / 3 GET-or-HEAD redemptions; stream tickets live 1 h and are reusable;
  1024-ticket cap; owner profile deletion invalidates tickets. The dashboard gate admits ticketed
  GET/HEAD for `/api/fs/download` and `/api/files/stream` only; no `/api/files/download` tickets.
- `GET /api/media/proxy?url=` — allowlisted CDN image proxy (`fal.media`, `fal.run`,
  `v3.fal.media`, `storage.googleapis.com`, subdomains of the fal hosts), rejects non-http(s) or
  invalid URLs 400, disallowed hosts/redirect hops 403, non-image extensions/content types 415,
  25 MiB cap 413, follows at most 3 redirects while staying allowlisted, and returns
  `{data_url}`. Fetching goes through the injectable `MediaProxyFetcher` seam (default blocking
  reqwest client with 20 s timeout, redirects disabled per hop; tests inject deterministic
  responses).

### Agent plugin mutations (`plugins_admin.rs`)

- Injectable `AgentPluginDriver` seam (`install`, `update`, `update_all`, `activate`) on
  `DashboardState`; tests inject a fake. The default local driver validates and copies a local
  plugin directory (bounded 2000 entries / 16 MiB file / 64 MiB tree, symlinks refused, staging
  rename, force replacement), writes `plugins.enabled`, and returns the upstream install shape
  (`plugin_name`, `warnings`, `python_dependencies`, `missing_env`, `enabled`,
  `gateway_reloaded:false`, `activation`, `restart_required:false`, `known_issues`); responses strip
  `after_install_path`. Remote/catalog installs return an explicit 400 without an injected driver.
- `POST /api/dashboard/agent-plugins/install` validates `identifier`/`catalog_name` before the
  bounded blocking body (400 `Provide an identifier or a catalog_name.`).
- `POST /api/dashboard/agent-plugins/update-all` delegates to the driver (default empty
  `{results:[], skipped:[], current:0}`).
- `POST /api/dashboard/agent-plugins/{name}/enable|disable` resolves canonical key/manifest
  name/directory alias/unique leaf, comment-preservingly updates `plugins.enabled` and
  `plugins.disabled` under the shared state write lock (purging aliases from the opposing list),
  reports `unchanged`, `restart_required` (true for a changed disable), and activation summary for
  an enable.
- `POST /api/dashboard/agent-plugins/{name}/update` accepts optional
  `{accept_capabilities, force}`, passes client-decides results (`consent_required`,
  `scan_blocked`) through as 200 for the UI, maps other failures to 400 `detail`, and restricts
  targets to user plugins.
- `DELETE /api/dashboard/agent-plugins/{name}` removes a user plugin tree under
  `<profile>/plugins` (symlinks unlink only; bundled refusal; canonical root confinement) and
  scrubs enabled/disabled aliases, `plugins.entries` grants and `memory.provider`.
- `POST /api/dashboard/agent-plugins/activate` validates `{name, home}` (sanitized name, existing
  Hermes profile home served by this host) and returns `{ok:true, activation}` or
  `{ok:false, error:"Plugin did not load in the backend"}` from the driver; default activation
  returns an upstream-shaped summary for a valid, enabled manifest.
- Wildcard mutation routes are dispatched by a single `/api/dashboard/agent-plugins/{*rest}` route
  so category plugin names (`web/exa`) work without colliding with static install/update-all/
  activate routes.

## Tests

- `crates/gateway/src/api_server/dashboard/slice4_tests.rs` (loopback/tempdir/fake seams, no
  network/sleeps):
  - fake `GhRunner`: auth cache + `refresh`, missing `gh`, ship-info PR/auth/non-directory,
    pr-list branch/number GraphQL chunks/cross-repo filter/empty short-circuit, create-pr error
    tail/unavailable/success;
  - managed files: auth gate, mkdir/relative lock, upload/read/list metadata, overwrite conflict,
    sensitive denial, `..`/outside denial, multipart upload-stream, delete guards/recursive,
    download/stream headers/nosniff/Range/HEAD/415/sensitive 403, ticket mint/redeem/scope/use
    limits/profile auth, media proxy URL/host/extension/content-type/redirect checks and fake fetch
    calls;
  - agent plugins: auth gate, enable/disable comment preservation + canonical key/aliases,
    pristine update consent pass-through/force forwarding, injected install strip path, update-all,
    activation home validation/failure outcome, delete cleanup, default local-directory install
    (validation, remote refusal, duplicate/force, enable + activation).
- Existing dashboard, admin, admin-routers, session, chat-runtime, model/provider, themes/plugins,
  cron, git, profile, ops, MCP, memory, vault and slice 2/3 suites remain untouched and green.

## Gaps / bounded behavior

- Git: `gh` command timeout/single-flight probe sharing is not modeled (the 5-minute cache is
  process-local, one probe per miss); create-pr does not surface push failures (best-effort push as
  upstream); no GitHub-hosted app/device login flow.
- Files: host-local only — no SSH workspace backend, Docker/session `/workspace` sandbox
  translation, live-SQLite 409 admission, file-ticket browser-credential rotation generations,
  multi-range/multipart Range responses, session-cwd-relative download tickets, or `/api/files/ticket`
  surface gating; stream reads the file into memory for Range/full responses; `/api/files/download`
  does not accept `?token=`.
- Media proxy uses the default reqwest fetch only behind the allowlist; no proxy environment
  overrides or content sniffing beyond the response Content-Type header.
- Agent plugins: no remote git/catalog clone/pull, Python dependency installation, capability
  re-pin delta flow, plugin scan/quarantine engine, toolset platform list bookkeeping on toggle,
  `plugins.entries` grant creation, or Python backend loading/activation; update/update-all are
  delegated to the injectable driver (default refusal/empty outcome); activation returns a bounded
  summary rather than loading Python code in-process.
- Still unported from the remaining routers inventory: local-models dashboard routes,
  gateway multiplexer/backend migration routes (`/api/gateway/migrate*`, `/api/hermes/update*`
  receipts/spawn), Webapp window/launch/socket tickets, host-terminal/display/audio streaming
  WebSockets, and cron `/api/cron/fire` dashboard surface (gateway API route already owns fire).
