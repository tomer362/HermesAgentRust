# Dashboard runtime surfaces — depth slice 2 parity

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/web_routers/{local_models,actions,backend_migration,webapp,display,audio}.py`,
`hermes_cli/web_server_surface.py`, `hermes_cli/web_session_sockets.py`,
`hermes_cli/web_host_terminal*.py`, `hermes_cli/browser_credential.py`,
`hermes_cli/web_routers/_common.py` and the `tests/hermes_cli/test_webapp_*`,
`test_display*`, `test_local_models*`, `test_backend_migration*`, `test_update*` suites.

This slice extends the bounded dashboard surface under
`crates/gateway/src/api_server/dashboard/` without changing existing auth/CSRF/host-guard/OIDC/
WS/PTY/session/model/provider/themes/plugins/cron/git/profile-scope routes or their tests. Every
route sits behind the existing dashboard auth/CSRF/host gate; unknown `?profile=` values use the
shared scope 400/404 mapping. New seams live on `DashboardState` and default to bounded real
behavior or explicit refusals.

## Implemented routes and modules

### Local models admin (`local_models_admin.rs`, `assets/local_models_catalog.json`)

- `GET /api/local-models/status`, `GET /api/local-models/hardware`, `GET /api/local-models/catalog`:
  config/backend/snapshot state plus staged GGUF rows (split parts completeness-checked),
  machine hardware budget facts and curated catalog rows priced for the planning budget
  (`models/` and `models/assets/` live under the machine state root, never a profile subdir).
  Split-part ids strip `-00001-of-0000N` suffixes consistently before download/activate/delete.
- `POST /api/local-models/runtime/install` (`backend`: `auto`/`cuda`/`vulkan`/`metal`/`hip`),
  `POST /api/local-models/download` (`model_id`: catalog family or exact variant id, already
  downloaded short-circuit), `POST /api/local-models/download/pause`,
  `POST /api/local-models/download/resume` (restart from retained plan with `can_pause`/
  `pause_requested`/`can_resume` flags and byte progress), `DELETE
  /api/local-models/models/{model_id}` (all split parts plus catalog mmproj/draft/MTP assets),
  `POST /api/local-models/quickstart` (one-at-a-time lock `409 Setup is already running`,
  install/download/server default sequence, re-prices after runtime install when applicable),
  `POST /api/local-models/server` (`start`/`stop` toggling `local_runtime.enabled`),
  `POST /api/local-models/eject`, `POST /api/local-models/activate` (staged-only job writing
  `model.provider=llamacpp`/`model.default` through the comment-preserving config writer under
  `state_write_lock`), `GET /api/local-models/jobs` + `GET /api/local-models/jobs/{job_id}`
  (bounded 64-entry in-memory job table; running/paused first then 20 recent),
  `GET /api/local-models/search` (empty `q` short-circuit, missing `q` 422, injectable HF seam),
  `GET /api/local-models/search/files`, `POST /api/local-models/download-browsed` (GGUF path
  validation, split-name id derivation, already-downloaded check), and `POST
  /api/local-models/sideload` (existing `.gguf` hard-link with copy fallback into managed models;
  original untouched).
- External work (hardware probe, runtime install, network download, unload/server lifecycle,
  HF browser search) runs on `spawn_blocking` through the injectable `LocalModelsRuntime` seam;
  tests inject deterministic fakes and tempdirs. The default download transport is bounded HTTP
  with `.part` resumable range support; default runtime install/HF browsing refuse explicitly.

### Gateway multiplexer and backend migration (`backend_migration_admin.rs`)

- `GET /api/gateway/migrate/plan`, `POST /api/gateway/migrate` (multiplexer preflight/apply via
  `MigrationHost::multiplex_plan`/`launch_multiplex`): profile listing from machine state root,
  `gateway.multiplex_profiles` + `gateway_state.json` `served_profiles` detection, interrupted
  and already-multiplexed detection, blockers → 409, already multiplexed → 409
  `already_multiplexed`, one profile → 409 `nothing_to_do`, detached spawn outcomes mapped to
  `{ok,pid,name:"gateway-migrate",profile}` / 409 already_running/not_started/unsupported /
  500 spawn_failed.
- `GET /api/gateway/migrate/backends/plan`, `GET /api/gateway/migrate/backends/status`,
  `POST /api/gateway/migrate/backends/apply`, `POST /api/gateway/migrate/backends/restore`:
  manifest/refusal/log reads under the target profile home (`backend_migration.json`,
  `backend_migration/detached-refused.json`, `logs/backend-migration.log`); plan view emits
  `text`, `expect_token` (`plan_token` hash of old/new addresses + supervisor identity),
  `found`, blockers/forceable/unsupported/takes_over/notices and profile-qualified commands
  (`hermes -p <profile> ...`). Apply is fail-closed: unknown profile 404, launcher busy, live
  same-process run (`already_running`), unreadable/failed/running manifest (`manifest_unreadable`
  / `unfinished_run`), `nothing_to_do`, plan drift (`plan_changed` + fresh plan), blockers,
  unsupported and launcher outcomes all answer 409/202/500 with upstream error codes and start
  nothing. Restore requires a `done` manifest. Responses carry key names only (never argv/cwd/
  env), scrub this home's `HERMES_DASHBOARD_*` values and URL userinfo, and `status` adds a
  bounded/redacted log tail, `served_by` surface, `launcher:null`, commands and injectable
  `now`. `apply` validates strict JSON fields (`address` HOST:PORT, booleans, `expect`).

### Hermes self-update (`update_admin.rs`)

- `POST /api/hermes/update`: injectable `UpdateRuntime::admission` refusals (`commit-build`,
  `dashboard_update_managed_externally`, `docker_update_unsupported`, `apt_update_required`,
  `nix_update_unsupported`) return HTTP 200 `{ok:false,pid:null,name:"hermes-update",error,
  message,update_command}` and write a minimal `0600` `refused` receipt best-effort; existing
  running update returns `{already_running:true,pid,action_id}`; fresh spawn returns a 32-hex
  `action_id` and pid; spawn errors are redacted/bounded.
- `GET /api/hermes/update/check?force=&profile=`: install-method detection (env stamp,
  `.install_method`, managed system, nix store prefix, git dir/worktree file, `HERMES_PROJECT_ROOT`
  override), commit-build and managed-runtime shapes, method-specific refusal messages,
  unreachable-source message, latest/held/rollback release wording, bounded 20-row commit list
  (7-char sha, unix seconds), channel/branch/source_version.
- `GET /api/hermes/update/receipt`: reads `<state-root>/logs/update_receipts/latest.json` (404
  when absent) and returns `{receipt, summary}` with outcome/timestamps/action id/pre+post shas/
  version, sorted unique `fleet_states`, bounded `followups` and `user_action`.
  Default runtime `record_refusal` writes atomic `0600` `latest.json` + per-run receipt.

### Webapp handoffs, socket tickets, host terminal and display (`webapp_admin.rs`)

- Surface policy table (`serve`/`dashboard`/`gateway`/`webapp`) with `DashboardState::ui_surface`
  defaulting to `gateway` and a test/config setter. Private launch handoffs exist only on the
  `webapp` surface when `auth_required == false`; `/webapp/launch`, `/webapp/window` and
  `/webapp/window-session` are public handoff paths (host guard + origin/CSP still apply).
- `POST /api/webapp/window-ticket` issues one-use 30 s 43-char URL-safe tickets (bounded 128
  pending → 429), `POST /webapp/window-session` requires a same-origin `Origin` and
  `X-Hermes-Window-Ticket`, returns `{token}` with `no-store`: single use; launcher-carried
  tickets check the injectable peer-owner seam before burning the ticket; tickets record only a
  monotonic browser credential generation, rotated on `/auth/logout` (pending handoffs die).
  Launch/child-window pages carry nonce CSP, `no-referrer`, `no-store` and sanitized
  `X-Forwarded-Prefix`.
- `POST /api/webapp/socket-ticket?socket=&profile=` mints 30 s one-use tickets named for
  `gateway`/`host-terminal`/`speak-stream`/`transcribe-stream`/`relay` when the surface policy
  allows; unknown socket 400, wrong surface 404, gateway profile validated (sibling allowed,
  unknown 404), mint audited with no-store response.
- `WEBSOCKET /api/host-terminal`: ticket-only upgrade (`ws_authenticate_ticket_only` requires a
  `host-terminal`-scoped ticket; no token/cookie/unnamed ticket), origin check, webapp-surface +
  loopback-or-authenticated bind policy, profile/cwd/dimension validation, bounded connection
  slots, `\0HERMES_TERMINAL_META:` metadata frame with 43-char `terminalId`, binary output
  chunks ≤ 64 KiB, text/binary input ≤ 64 KiB (ANSI resize escape and JSON resize control map to
  PTY resize), per-connection transport seam (default wraps `spawn_direct`), output EOF sends
  closed metadata + close 4410, spawn failure writes a red error line + 1011, logout/session
  revocation closes 4401, oversized input closes 1009.
- `WEBSOCKET /api/display/ws?display_ticket=`: display tickets are minted by RPC
  `display.observe` in `hermes-rpc` (`DisplayRuntimeState::mint_ticket`, 30 s single-use,
  pinned to profile home + minted viewer id; `RpcServer::consume_display_ticket` consumes once).
  Host/origin checked before accept; ticket refusal closes 4401 after accept; transport failure
  or RFB EOF closes 4001; binary frames bridge both ways bounded to 1 MiB; text frames close
  1003; bounded display viewer slots; logout cancellation close 4401.

### Audio / TTS / STT streaming WebSockets (`audio_admin.rs`)

- `WEBSOCKET /api/audio/speak-stream`: shared `ws_authenticate` (one-use socket ticket,
  unnamed native ticket, token/cookie; login cookie sockets tracked for logout revocation),
  origin check, profile scope, bounded WS slots, 256 KiB frame/message cap.
  Client text deltas + `{"done":true}` incrementally sentence-chunk through the shared
  `speech_tts_streaming::SentenceChunker` (config `tts.streaming.min_len`, reasoning-block
  stripping, overflow cap and 500ms idle-flush polls), clean through
  `speech_text::strip_markdown_for_tts`, split at 4000-char provider cap and synthesize through the injectable
  `AudioRuntime::synthesize_sentence` seam; the default runtime tries streaming TTS
  (OpenAI/Gemini/ElevenLabs/xAI plus managed `nous` through the `openai-audio` gateway) via
  injectable HTTP/WebSocket seams, falls back to the shared Rust TTS tool, decodes 16-bit mono
  WAV directly and routes non-WAV/stereo audio through the injectable `SpeakAudioDecoder` /
  `FfmpegSpeakDecodeRunner` (`ffmpeg` pipe, 60s timeout, 64 MiB cap), returning `fallback` when
  synthesis produced nothing. Server protocol: deferred
  `{"type":"start","sample_rate":N,"channels":1}` on first PCM, binary PCM chunks ≤ 32 KiB,
  `{"type":"end"}` on completion, `{"type":"fallback"}` when synthesis produced nothing,
  `{"stop":true}`/binary/unparseable/disconnect barge-in, oversized text > 64 KiB closes 1009.
- `WEBSOCKET /api/audio/transcribe-stream`: same auth/origin/profile/slot/frame guards. Client
  sends `{"sample_rate": N}` (8000..=48000), binary PCM frames, then `{"eos":true}`.
  Injectable `AudioRuntime::open_transcribe_stream` returns a session or `Ok(None)` to answer
  `{"type":"error","message":"no live STT for the configured provider"}` for fallback to
  `/api/audio/transcribe`. The default runtime opens a live
  `speech_streaming::open_streaming_session` when `stt.streaming` is enabled with a built-in
  wire/credentials using the bundled `TungsteniteStreamingConnector`, resamples input rates to
  16 kHz, forwards partials through the runtime channel and finalizes off the async runtime.
  Partial text is forwarded as `{"type":"partial","text":...}` in order, final result as
  `{"type":"final","transcript":...,"provider":...}`; finalize errors are redacted; invalid
  rate/disconnect cancels the session; session close 4401 on logout revocation.
- `GET /api/audio/voice-config`: reports the live `stt.streaming` capability probe, resolves
  explicit managed `nous` TTS/STT selections through the `openai-audio` gateway (model
  coercion, direct-key isolation, upstream relay reasons when unavailable), ships the sorted
  Whisper hallucination phrase list + repeat regex and forwards `tts.openai`
  `language`/`consent_attestation` in `extra_body`.

## Tests

- `crates/gateway/src/api_server/dashboard/runtime_depth2_tests.rs` (deterministic
  tempdir/loopback/fake-seam, no network, no sleeps):
  - local-models auth gate, status/split staging/hardware/catalog, runtime install job with
    progress, gated download pause/resume with `.part` plan completion, already-downloaded
    short-circuit, split/model+asset delete, quickstart lock + config writes, browsed download,
    activate job, server start/stop, eject, HF search/browse success/failure and validation,
    sideload hard-link/already-present/refusal, job list/get/unknown and profile 404;
  - backend migration plan secret/userinfo scrubbing + token/commands, unknown profile 404,
    address/body validation, plan drift, apply launch options, busy/unconfirmed/refusal/
    spawn-failed outcomes, nothing-to-do/blockers/unsupported, unreadable/unfinished/live
    manifests, restore none/done, bounded redacted log status, refusal marker qualified steps,
    multiplex plan blockers/already/no-op/launch/busy;
  - Hermes update refusal receipt `0600` + receipt summary, already-running spawn, fresh
    spawned action id, redacted spawn failure, update-check unreachable/latest/held/rollback
    commit bounding/managed/docker/apt/nix/commit-build/profile scopes;
  - Webapp gateway-surface denials, public launch/window pages + prefix validation + CSP,
    one-use same-origin window redemption, launcher peer-owner check without burn, printed
    launch ticket, logout generation rotation, socket ticket surface/policy/profile/no-store,
    pending handoff 429 cap;
  - host-terminal ticket-only auth, socket scoping, origin/cwd/dimension validation, metadata
    shape, binary output, text/binary input, ANSI + JSON resize controls, oversize close 1009,
    single-use replay, EOF closed metadata + 4410, spawn failure 1011, non-webapp refusal;
  - display ticket mint via `display.observe`, missing/unknown/replayed tickets 4401,
    origin-before-consume, transport binary bridge both ways, text 1003, transport failure 4001
    still burns ticket, RFB EOF 4001;
  - audio stream missing/wrong-socket/replayed/cross-origin refusals, speak-stream incremental
    PCM/start/end, fallback, empty start+end, oversize text 1009, unnamed native ticket, live
    transcribe partial/final, no-live-STT typed error, invalid sample-rate cancel, redacted
    finalize error, cookie-session logout close 4401; `audio_runtime_tests.rs` covers the
    default runtime's streaming TTS + managed `nous` route, sync WAV/ffmpeg decode fallback
    seam, live STT session resampling/partials and voice-config managed/hallucination fields.
- Existing dashboard, admin, admin-routers, session, chat-runtime, model/provider, themes/
  plugins, cron, git, profile, ops, MCP, memory and vault suites remain untouched and green.
- Module unit tests in `hermes-rpc` `display.rs`/`server.rs` cover ticket mint/consume and
  single-use semantics through the existing RPC display test suite.

## Gaps / bounded behavior

- Local models: the managed llama.cpp runtime binary/supervisor, hardware nvidia-smi/GPU probes,
  HF network transport, draft-optional install semantics, server rescan/restart orchestration
  after downloads and quickstart re-pricing after a runtime install are simplified seams; the
  default runtime has no embedded runtime installer/HF browser and refuses explicitly. Model
  planning uses a conservative variant-last selection and one planning budget rather than the
  full upstream physics estimator/context-window overrides. Download jobs are in-memory per
  process (no durable resume ranges across restart).
- Backend migration/multiplex: host backend discovery, systemd/launchd/linger probes, running
  turn inspection and detached launcher reporting are injectable seams; the default host has
  no old-backend scanner (plan reports nothing to move). Multiplex apply does not re-scan or
  interrupt live sessions itself (the spawned `hermes gateway migrate --multiplex --yes`
  child owns them); status `launcher` is null rather than reading a detached launcher report
  file. Backend apply plan drift with a different requested address re-plans without the
  address override as upstream does.
- Hermes update: source check (GitHub/git fetch), install-method sniffing beyond local stamps,
  action log/receipt mirroring to the root home across profiles, and spawned CLI update child
  behavior remain seams/CLI-owned; the dashboard routes never execute a real update in tests.
  Default source check returns unreachable (`None`) rather than calling the network.
- Webapp/host terminal: host-terminal persistence/reattach tokens, 15 min retained tails,
  cross-process reaper, SSH relay terminals and Windows/pwsh shell ladder are simplified (each
  socket spawns a fresh PTY through the injectable transport; default shell ladder covers
  cmd.exe on Windows and local zsh/bash/sh). Launcher peer-owner check defaults to Windows-only
  (Linux `/proc/net/tcp` peer-uid check is not wired in the injectable closure). Browser
  credential rotation is per-process on logout; socket tickets minted under a cookie session
  are revoked by session revocation, while deployment-token sockets have no credential
  rotation (the deployment token is process-stable in this port). Display RPC lease
  `RfbClientFilter` pointer/keyboard gating and lease-change eviction (`control-taken` 4000)
  are not embedded in the RFB WebSocket bridge (the RPC display lease and viewer hashes are
  ported separately); the bridge relies on the single-use display ticket + transport seam.
- Audio streaming: default `speak-stream` prefers streaming TTS providers (bundled
  `tokio-tungstenite` xAI connector + HTTP wires; managed `nous` goes through the `openai-audio`
  gateway) and falls back to the sync TTS tool decoded through WAV fast path or the injectable
  `ffmpeg` decode runner seam; the ffmpeg binary itself is not bundled, so hosts without it get
  `fallback` for non-WAV output. It uses the shared
  `speech_text::strip_markdown_for_tts` cleaner and `speech_tts_streaming::SentenceChunker` with
  `tts.streaming.min_len`, reasoning-block stripping, buffer cap and upstream-style idle flush
  polls (punctuation-ending buffers flush after 500ms, others after ~2s); the config voice-config
  route reports the parsed `min_len` (default 20), live streaming capability and managed
  gateway routes. Default `transcribe-stream` opens built-in live STT wires when `stt.streaming`
  is enabled (bundled `TungsteniteStreamingConnector`, input-rate resampling, partial
  forwarding, 20s finalize wait) and otherwise answers the typed "no live STT" error so clients
  fall back to `POST /api/audio/transcribe`; plugin streaming sessions are not adapted.
  Lease warm-up remains the existing no-op seam.
