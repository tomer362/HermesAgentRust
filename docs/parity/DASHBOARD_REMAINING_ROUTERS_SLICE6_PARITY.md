# Dashboard remaining web routers — slice 6 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{files,uploads,cron,profiles}.py`, `agent/file_safety.py` and
`hermes_cli/home_data_layout.py` credential-store inventories.

All 22 `files.py`/`uploads.py` routes, all 14 `cron.py` routes (13 dashboard UI routes plus the
public `/api/cron/fire` webhook owned by the gateway API server) and all 20 `profiles.py` routes
are already registered by the earlier slices (`files_admin.rs`, `managed_files_admin.rs`,
`uploads_admin.rs`, `cron_admin.rs`, `profiles_admin.rs`, `profiles_extras.rs`,
`profiles_fanout.rs`). Slice 6 therefore closes bounded semantic gaps in those routers without
changing route paths or existing behavior/tests. Every route remains behind the existing
dashboard auth/host gate; deterministic loopback/tempdir tests live in
`crates/gateway/src/api_server/dashboard/slice6_tests.rs` (no network, no sleeps).

## Implemented

### Files / filesystem depth (`files_admin.rs`, `managed_files_admin.rs`, `file_http.rs`, `fs_safety.rs`)

- **Session-bound `/api/fs/*` paths**: `GET /api/fs/read-text`, `GET /api/fs/read-data-url`,
  `GET`/`HEAD /api/fs/download` and `POST /api/fs/write-text` accept `session_id` (query, or JSON
  body on write). The id resolves within the selected `?profile=` scope (exact id, title or unique
  prefix); blank/unknown/cross-profile ids fail closed 404 and non-string body ids answer 400.
  Relative paths resolve against the session's stored `cwd` when present (upstream session
  workspace base), else the profile's default cwd. Managed `/api/files/download` now validates
  `profile`/`session_id` with the same rules as `/api/files/stream`.
- **`/api/fs/read-data-url` validators**: responses carry `Cache-Control: private, no-cache` and
  a strong `ETag` derived from path/size/mtime/inode (cross-platform mtime fallback); matching
  `If-None-Match` (including weak `W/` tags and `*`) answers empty `304 Not Modified` before
  reading the file, and rewriting the file changes the tag.
- **Range-aware `/api/fs/download`**: shared `file_http::file_response` now serves single byte
  ranges for the host-fs download as well as managed files (`Accept-Ranges`, `206 Partial
  Content`, `Content-Range`, `416` with `bytes */len`), `HEAD` never reads a body, and the
  existing 128 MiB download cap remains. Range parsing/response logic moved into the shared
  `file_http` module (one module referenced by both routers).
- **Content types / charset**: managed text downloads add `; charset=utf-8` like upstream
  Starlette `FileResponse` (`text/plain` -> `text/plain; charset=utf-8`); `/api/fs/download`
  keeps its existing byte-for-byte `text/plain` expectation. Both MIME tables gained common
  source/text/document extensions (`.css`, `.csv`, `.md`, `.js`, `.ts`, `.py`, `.rs`, `.toml`,
  `.xml`, `.yaml`, ...).
- **Credential-store denylist expansion**: `fs_safety` mirrors upstream credential basenames and
  trees: `.op.env`, `_netrc`, `.pgpass`, `bws_cache*.json`, `op_cache.json`,
  `photon-sidecar.json`, `backend_migration.json`, `.azure`, `.config/gcloud`, `mcp-tokens`,
  `pairing`/`platforms/pairing`, `whatsapp/session`/`platforms/whatsapp/session`,
  `matrix/store`/`platforms/matrix/store`, plus resolved home-credential directories/files
  (symlinked `~/.ssh -> ~/keys` targets fail closed). Managed list/read/download and fs
  read/write checks use the resolved guard.
- **Write-chain / namespace guards**: managed writes and `/api/fs/write-text` refuse Windows NT
  namespace paths (`\\?\`, `\\.\`, `//?/`, `//./`) before resolution, and walk up to 40 leaf
  symlink hops so an alias chain (`alias.txt -> config.yaml -> placeholder.txt`) cannot overwrite
  a sensitive intermediate name; loops/overlong chains fail closed.
- **Media proxy / clipboard upload**: `/api/media/proxy` allowlist adds `*.fal.run` (matches
  upstream `*.fal.run` alongside `*.fal.media`). Clipboard image upload cleans up its target on
  write failure or if the profile home is deleted while writing (404), with fsync + 0600 write.

### Cron UI depth (`cron_admin.rs`)

- **Trigger semantics**: `POST /api/cron/jobs/{job_id}/trigger` now resumes a paused/disabled
  job before queueing (upstream force flag), refuses a live durable `cron_claims` row with `409
  Job is already running or was claimed by another scheduler`, refuses completed jobs with 409,
  and preserves the one-shot self-removal response shape (`enabled:false, state:"completed"`)
  when the refreshed job record is gone.
- **Run-history reconciliation**: `GET /api/cron/jobs/{job_id}/runs` merges duplicate ledger rows
  for one occurrence (`cron_claims` + `cron_outcomes` + `cron_cancellations`, reason preserved),
  folds terminal attempts into matching cron sessions (cancelled sessions get the upstream
  `CANCELLED · <reason>` title), pairs output docs with their closest ledger attempt within the
  300 s window (`SUCCEEDED · <preview>` / failure label titles), emits metadata-only
  `cron_output:<job>:exec:<n>` (`source:"cron_ledger"`) rows for terminal attempts without
  sessions/docs (kept distinct from `cron_output` doc rows so existing `/runs` selection stays
  stable), strips a UTF-8
  BOM from output docs, and keeps live claims in the existing `status:"claimed"` row shape with
  `scheduler_owned:true`.

### Profile content parity (`crates/config/src/profile_config.rs`)

- `read_identity_text` strips a leading UTF-8 BOM (upstream `utf-8-sig`), so
  `GET /api/profiles/{name}/soul` returns BOM-free content while byte-exact reads of other
  profile files are unchanged.

## Tests

`slice6_tests.rs` loopback tests: unauthenticated fs gate; session-bound read-text/read-data-url/
download/write-text using the session cwd; sibling-profile/unknown/blank/non-string session
rejection; read-data-url Cache-Control + strong/weak ETag 304 and change invalidation;
`/api/fs/download` partial GET/HEAD/416; NT namespace refusal; managed symlink-chain write
refusal, expanded credential denylist and list filtering, managed text charset download,
`*.fal.run` proxy through the injectable media seam, and SOUL BOM stripping; cron paused-trigger
resume/queue, live-claim 409, succeeded output-doc pairing, failed metadata row, and cancelled
session-title folding. Module tests cover `file_http` range/charset/disposition helpers,
`fs_safety` expanded stores/resolved home stores/NT namespaces, and `profile_config` BOM
stripping.

## Gaps / bounded behavior

- No SSH workspace backend, Docker/session sandbox path translation, or live-SQLite 409
  admission; session binding uses the session's stored `cwd` (not a per-session sandbox map) and
  `?profile=` only scopes local profiles. `/api/fs/read-text` has no ETag (only read-data-url),
  responses are still buffered reads (no streaming chunk loop), and only single-range requests
  are supported (multi-range 416/ignored).
- Cron trigger only queues the job for the Rust scheduler's next tick (no in-process manual
  runner) and checks the durable `cron_claims` table for in-flight ownership. Run-history
  reconciliation uses the local claims/outcomes/cancellations tables plus output docs and
  time-window session matching (no unified-runtime `cron_execution_id` exact binding, no
  executions.db terminal succeeded/failed detail beyond missed/unknown, no remote
  scheduler-provider reconcile, and plugin-contributed blueprints remain unported).
- Profile wrapper alias creation/model-cache clearing, credential mirroring/`share_auth`,
  live multiplexer profile hot-serving, and sidebar cache/singleflight remain the documented
  gaps from earlier slices; slice 6 only adds SOUL BOM handling for the profiles router.
