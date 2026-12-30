# Dashboard remaining web routers — slice 2 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{audio,messaging,messaging_relay,transfer,webapp_access,webapp,uploads,pairing,status,skills,profiles}.py`,
`hermes_cli/gateway_connections.py`, `hermes_cli/gateway_connections_normalize.py`,
`hermes_cli/gateway_connections_oauth.py`, `hermes_cli/gateway_connections_probe.py`,
`agent/learning_graph.py`, `agent/learning_mutations.py`, `speech/voice/client_config.py`,
`speech/voice/live.py` and related `tests/hermes_cli/*` suites.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests. Every
route sits behind the existing dashboard auth/CSRF/host gate unless explicitly public (the
gateway-connection OAuth loopback callback page, matching upstream's public path list). Unknown
`?profile=`/body `profile` values use the shared scope 400/404 mapping; sibling profile support is
explicit where upstream defines it. New seams are injectable on `DashboardState` and default to
bounded real implementations or explicit refusals.

## Implemented routes and modules

### Pairing (`pairing_admin.rs`)

- `GET /api/pairing`, `POST /api/pairing/approve`, `POST /api/pairing/revoke`,
  `POST /api/pairing/clear-pending` over the shared `gateway::pairing::PairingStore` with
  `?profile=`/body profile scoping (sibling stores isolated, unknown profile 404).
- Pending request ids and one-time codes route to `approve_request`/`approve_code`, code lockout
  maps to `429 Too many login attempts`-shape detail with the upstream message, invalid/missing
  targets answer 400/404, and mutations append audited principal/profile/platform/user-id metadata
  (never codes) to the dashboard auth audit log.

### Skills Hub REST (`skills_hub_admin.rs`)

- `GET /api/skills/hub/sources` (source ids/labels/searchable/rate-limit flags, index availability
  + featured rows, installed hub provenance map), `GET /api/skills/hub/official` (local optional
  catalog with category + installed flags), `GET /api/skills/hub/search` (q/source/limit 1-50 with
  source counts), `GET /api/skills/hub/preview` (SKILL.md text + sorted file manifest, binary
  placeholder), `GET /api/skills/hub/scan` (quarantine-stage + Skills Guard scan, findings,
  severity counts, install policy reason, reserved-origin trust rules), `GET
  /api/skills/hub/updates`, and `POST /api/skills/hub/{install,uninstall,update}`.
- Backed by `hermes_tools::skills_hub` (shared quarantine/scan/install/uninstall/update paths and
  lock/audit/usage provenance) with a profile-scoped `SkillsHubFactory` seam; reads/writes respect
  hub profile settings and taps. Install/update are bounded synchronous operations (no spawned CLI
  action/PID), and update reinstalls available bundles through `reinstall_bundle`.

### Profile extras and sidebar fan-out (`profiles_extras.rs`, `profiles_fanout.rs`)

- `GET /api/profiles/{name}/setup-command` (`hermes setup` for default, `<name> setup` otherwise),
  `PUT /api/profiles/{name}/model` (provider/model validation against built-in + target profile
  custom providers, comment-preserving `write_profile_model` under the state-write lock), bounded
  `POST /api/profiles/{name}/describe-auto` (resolution 400/404 preserved; returns upstream-shaped
  `{ok:false, reason, description:"", description_auto:false}` because the auxiliary LLM round trip
  is not embedded).
- `GET /api/profiles/sessions/sidebar` aggregates batched `recents`/`cron`/`messaging` slices
  across all profiles or one `recents_profile` (one scope for all three slices), enforces
  `recents_exclude`/`messaging_exclude` source filters, min-message=1/archived-exclude/recency
  ordering, pinned backfill, per-profile usage (`tokens` = input+output, cost, session total),
  truncation flags, failed-load slices (`failed`/`retry`/`errors` without `sessions`) and partial
  `profiles_failed`/`storage` maps instead of hiding a profile read error. The project preview tree
  now also carries `label` and `isNoProject` fields for cross-profile UI compatibility.

### Portal / Cloud / learning graph / host status (`portal_admin.rs`)

- `GET /api/portal` reads the profile config + `auth.json` providers.nous snapshot (logged-in,
  portal/inference URLs, provider, free/account tier, subscription URL, bounded feature states);
  never refreshes tokens or returns secrets.
- `GET /api/cloud/agents?org=` calls the install's Nous sign-in against the Portal through an
  injectable `CloudAgentsClient` seam (default bounded blocking HTTP client with 15 s timeout):
  maps agents to the trimmed shape, supports the 409 org-picker response, answers signed-out as
  `409 {detail:{code:"portal_signin_required", message}}` rather than dashboard 401, and maps
  transport/provider failures to 502 codes.
- `GET /api/learning/graph` builds the local learned-skills + `MEMORY.md`/`USER.md` journey graph
  with related-skill and lexical memory-skill edges, clusters, density stats and memory cards
  (SHA-256 fingerprint node ids); `GET/PUT/DELETE /api/learning/node` resolves skills by name and
  memory nodes by fingerprint/position, edits/archives skills through `SkillManage::apply_user`/
  `skill_usage::archive_skill` (pin guard + curator restore command message), edits/removes memory
  chunks through the memory store's locked mutation path (write-approval bypassed for the
  authenticated dashboard user, threat scan/budget preserved).
- `GET /api/ssh/ownership` (404 unless `HERMES_SSH_OWNER_NONCE` is configured; nonce never logged)
  and `GET /api/system/stats` (bounded std host/version/CPU snapshot, no Python/psutil probes).

### Gateway connections + reach (`gateway_connections_admin.rs`)

- Machine-level `<state-root>/gateway-connections.json` store: `GET/POST /api/gateway-connections`,
  `DELETE /api/gateway-connections/{id}`, `POST .../{id}/primary`, `POST .../launch-mode`,
  `POST .../last-used`, `POST .../{id}/test`, `GET/POST/DELETE .../{id}/oauth` (+ `oauth/start`,
  `oauth/complete`), `GET/POST/DELETE .../{id}/ssh`, and public callback
  `GET /webapp/gateway-connections/oauth/callback`.
- Normalization mirrors upstream's core rules: unique labels, slug ids, local entry pinned and
  non-removable, http(s) URL normalization, duplicate label/URL/SSH-target refusals,
  token-required token-mode remotes, forbidden header denylist/envelopes, SSH host/user/port/key/
  remote profile normalization, primary/last-used/launch-mode invariants, corrupt-store
  `.corrupt-<ms>` backup, revision counter, atomic 0600 writes, secret-free public registry
  (`tokenSet`/`tokenPreview`/`headerNames`), quarantined entry summaries.
- OAuth native PKCE flow: per-connection flight reuse + 10 min expiry + 64-flight cap, state and
  S256 challenge, bounded `/api/status` capability check, callback/redirect validation, code
  redemption with verifier, URL-bound token store (`gateway-connection-tokens.json`, 0600 atomic
  writes), token drop on remove/re-point/sign-out, status (`signedIn/provider/userId/expiresAt/
  pending`, never tokens). Probe uses saved token/headers or OAuth bearer against `/api/status`
  (8 s timeout, 401/403/HTTP/network classification, local identity shortcut).
- SSH reach lifecycle is bounded: status reports disconnected, connect answers `502` with
  `{detail:{message,kind:"not_supported"}}`, disconnect reports `disconnected:false`; no SSH process
  spawn or tunnel is embedded.

### Messaging platforms / onboarding / relay (`messaging_admin.rs`, `messaging_relay_admin.rs`)

- `GET /api/messaging/platforms` (signature, `.env` path, gateway start command, catalog of bundled
  platform ids with env-var card metadata from `OPTIONAL_ENV_VARS`, required-credential and
  token-free enabled/configured verdicts, relay-stamp suppression flags, state, gateway liveness,
  available=[]), `GET /api/messaging/platforms/signature`, `PUT /api/messaging/platforms/{id}`
  (allowlisted env keys, redacted-preview refusal, clear/save profile `.env`, comment-preserving
  `platforms.<id>.enabled` write, bounded hot-serve response), `POST
  /api/messaging/platforms/{id}/test` (disabled/missing-setup/gateway-down/connected verdicts),
  `POST /api/messaging/catalog/{name}/install` (bounded `{ok:false,error}` refusal — plugin
  installer not ported).
- WhatsApp onboarding `start/status/apply/delete`: 600 s TTL records, mode/allowed-user
  normalization, already-linked `creds.json` connected path, injectable launcher seam (default
  `501` refusal because the Node bridge is not ported), apply writes `WHATSAPP_MODE`,
  `WHATSAPP_DM_POLICY=pairing`, optional `WHATSAPP_ALLOWED_USERS`, `WHATSAPP_ENABLED=true` and
  `platforms.whatsapp.enabled`, then best-effort gateway restart outcome.
- Telegram onboarding `start/status/apply/delete`: injectable onboarding driver seam (default
  bounded HTTP against `TELEGRAM_ONBOARDING_URL`/setup service with 10 s timeout + error mapping),
  pairing records with poll token/token capture, `waiting`/`ready`/`expired`/`claimed` responses,
  numeric user-id validation/dedupe, env/config apply and restart outcome.
- Messaging relay `GET /api/messaging/relay`, `POST .../{platform}/link`, `GET .../link/{code}`,
  `DELETE .../{platform}/accounts/{user_id}` through an injectable `RelayControl` seam; default
  reports `503 {detail:{code:"gateway_not_answering",...}}` like a stopped/older gateway, seams
  map not-ready codes to 503 and other refusals to 409.

### Uploads (`uploads_admin.rs`)

- `POST /api/chat/file-upload` multipart staging: 16 MiB actual-byte cap + bounded request body
  (413), profile scope with sibling resolution and deleted/missing profile 404, safe basename
  normalization (ASCII `[A-Za-z0-9._-]`, <=120 chars, preserves suffix/compound/uppercase),
  `<profile>/uploads/web-<16hex>-<name>` with 0700 dir/0600 create-new write + fsync, seven-day
  stale `web-*` pruning without following symlinks, partial-write cleanup and optional
  `staged_upload` receipt when `monitoring.install_id` is configured.

### Audio / voice (`audio_admin.rs`)

- `GET /api/audio/voice-config` (STT/TTS client-direct resolution for built-in providers with
  profile-scoped env/keys, wire/provider/base_url/model/language/timeout/hallucination-filter/
  min_len fields, relay reasons for disabled/local/command/plugin/no-credential providers,
  `voice.client_direct` gate and `streaming:false`), `GET /api/audio/voice-live/status`
  (`chained`/`gpt-live`, available/model/voice/reason, never the key),
  `POST /api/audio/voice-live/session` (SDP validation, key resolution, injectable runtime seam
  defaulting to a bounded 30 s `/live/sessions` POST), `GET /api/audio/elevenlabs/voices`
  (profile `.env` key lookup, injectable runtime seam with default 10 s bounded fetch sorted/labeled
  voice metadata, 401/403 → available false/unauthorized, 502 otherwise), `POST /api/audio/speak`
  (`data:<mime>;base64,...` response through the shared Rust TTS tool or fake runtime),
  `POST /api/audio/transcribe` (data-URL/base64/mime/empty/25 MiB validation, temp staging under
  the profile audio cache, shared Rust STT tool or fake runtime, empty-transcript normalization),
  `POST /api/audio/tts-lease` and `POST /api/audio/stt-lease` (blank-lease 400, in-memory TTS lease
  registry counts/release, warm-up errors returned in body not HTTP errors, inactive release still
  works for an unknown/deleted profile). Provider/stt/tts/live/lease error text is always
  force-redacted before reaching clients.

### Backup / transfer / checkpoint prune (`transfer_admin.rs`)

- `POST /api/ops/backup` creates a bounded stored-ZIP (CRC-32) archive of the profile under
  `<profile>/backups/` (excluded runtime dirs, symlink skip, 100k-file/512 MiB caps, optional output
  confined to the backup directory, 0600 atomic publish); `GET /api/ops/backup/download` and
  `GET /api/ops/backup/chunk` (`offset`/`length` bounded to 8 MiB slices, base64 + size/done)
  serve only canonical regular files inside that profile's backup directory (403 outside, 404
  missing, 400 invalid).
- `POST /api/ops/transfer/chunk` bounded JSON/base64 uploads (8 MiB chunk cap, 32 GiB total,
  24-char hex upload ids, non-truncating idempotent append, offset-gap `409 {detail:{code:
  "offset_gap",received,message}}`, differing-byte refusal, stale-upload pruning after create).
  `POST /api/ops/transfer/restore` validates size + zip signature/EOCD, removes invalid uploads,
  prunes stale uploads, and calls an injectable `TransferRestore` seam with `keep_host=true`/
  `messaging_off=true`; default seam answers `501` (CLI import pipeline not embedded).
- `POST /api/ops/checkpoints/prune` runs a bounded legacy `checkpoints/legacy-*` retention pass
  (`checkpoints.retention_days`, regular files/dirs only, symlink skip, 2000-entry cap) and reports
  scanned/deleted/bytes_freed/errors without touching the git checkpoint store.

### Web Access (`webapp_access_admin.rs`)

- `GET /api/webapp-access/status`, `POST /api/webapp-access/start|stop|restart`: bearer/native
  dashboard principals only (cookie sessions 403), config-only `webapp:` block writes
  (`enabled`, `host`, validated `public_url`, preserving port/comments/unrelated dashboard keys),
  LAN/specific-address/wildcard host planning with UDP-route LAN address probe (no packet sent),
  public URL validation (https, non-loopback, no credentials/query/fragment), Nous sign-in
  requirement before any write, status mode (`public`/`lan`/`local`/null), invalid configured
  public URLs hidden, and restart through the shared injectable gateway restart launcher.

## Tests

- `crates/gateway/src/api_server/dashboard/slice2_tests.rs` (deterministic tempdir/loopback/fake
  seams, no sleeps):
  - pairing approve by request id/code, revoke, clear-pending, profile isolation, lockout 429,
    unknown profile 404, auth gate;
  - fake Skills Hub source: sources/official/search/preview/scan policy/install/uninstall/updates+
    update, installed provenance and auth gate;
  - profile setup-command/model pinning comment preservation/unknown provider/describe-auto,
    cross-profile sidebar slices/exclusions/usage/errors and unknown profile;
  - portal snapshot, signed-out + injected cloud-agents 409/200, learning graph nodes/edges/stats,
    node detail/memory/skill edit/delete/archive, system stats, SSH ownership shape;
  - gateway connections save/normalize/redact/0600 store/duplicates/edit inheritance/primary/
    launch-mode/last-used/remove guards, local + loopback probe, OAuth PKCE start/forged-state/
    complete/status/sign-out against a loopback fake remote, SSH CRUD + bounded refusal, corrupt
    store backup/repair;
  - messaging relay default 503 + injected fake success/503/409 mappings, platform status
    token-free/credential/relay-scope cases, profile-scoped update validation/redaction/env+config
    writes, test verdicts, catalog refusal, fake Telegram/WhatsApp onboarding start/poll/apply/
    cancel + profile writes;
  - multipart upload staging, filename normalization, sibling scope, stale prune/0600 mode,
    receipt, missing-file 400, oversize 413 with no partial file;
  - audio speak/transcribe validation, client voice-config relay/direct, GPT-Live status/session,
    ElevenLabs voices (no key/ok/unauthorized/502), TTS/STT leases + count/release/deleted-profile
    release/unknown-profile active 404, every error surface redaction;
  - backup create/download/chunks/path confinement, transfer chunk idempotency/gap/differing/limits,
    restore size/zip validation/fake seam/default 501, stale upload pruning, checkpoint legacy
    prune;
  - Web Access cookie refusal, status modes/invalid public URL hiding, no-Nous refusal, invalid
    public URL refusals, start public/lan config + dashboard key preservation + restart seam,
    stop/restart.
- Existing dashboard, auth, session, chat-runtime, model/provider, themes/plugins, cron, git,
  profile and ops suites remain untouched and green.

## Gaps / bounded behavior

- Audio streaming WebSockets (`/api/audio/speak-stream`, `/api/audio/transcribe-stream`) are
  now ported in `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md` (bounded PCM/STT seams; default
  live STT remains unavailable). Real warm-up/unload lifecycle for local TTS/STT engines and
  full streaming STT capability probing remain gaps; leases only track holders and call the
  injectable warm seam (default no-op).
- Webapp browser surface gating (`ui_surface == "webapp"`), Webapp window/launch/session/socket
  tickets, `/api/host-terminal`, `/api/display/ws` RFB bridge are now ported in
  `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md` (bounded seams/gaps there); host
  idle/retirement fences, SSH ownership runtime nonce management and full system stats
  (memory/disk/load/uptime) remain unported. Web Access omits Portal client registration/bundle
  building; its owner check rejects cookie sessions rather than a full native-grant model.
- Gateway connections: SSH tunnel/remote-serve lifecycle, OAuth access-token refresh/rotation on
  use, token-set undecrypted handling, cross-process store lock contention timing, and importing
  Desktop userData stores are not ported; OAuth route errors are bounded 400/502 distinctions.
- Messaging: plugin platform discovery/catalog installation, gateway adapter hot-reconcile/hot-serve
  and live runtime health probes, WhatsApp bridge process launching/QR streaming and media relay
  are not ported; Telegram onboarding depends on the external setup service through the driver.
- Transfer restore/import CLI pipeline (archive extraction/rollback, import-upload, import
  actions), backup manifest/quick snapshots and git checkpoint-store pruning are not embedded;
  restored uploads require the injectable seam. `/api/ops/import`, `/api/ops/import-upload`,
  `/api/ops/hooks` and credentials-pool routes belong to the admin-routers slice where present.
- Skills Hub install/update return direct bounded outcomes rather than spawned action ids;
  remote registry adapters follow the existing profile hub settings (network stays opt-in).
- Profile `open-terminal`, wrapper alias maintenance, describe-auto LLM generation, sidebar
  singleflight/TTL cache, PR transcript scanning, declared `projects.db` metadata and repo/lane
  grouping remain gaps.
- Files/fs managed-root routes, local models, MCP non-OAuth server CRUD, backend migration,
  update/gateway lifecycle actions remain outside this slice (see the admin-routers parity doc
  when merged and `PORT_SPEC/inventory.md`).
