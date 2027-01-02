# RPC remaining methods — slice 2 parity notes

Upstream reference: pinned `tui_gateway/` at `403e2102` (`methods_projects.py`,
`methods_config.py`, `methods_i18n.py`, `methods_onboarding.py`, `methods_prompt.py`,
`methods_voice.py`, `methods_display.py`, `methods_connectors.py`,
`methods_connectors_account.py`, `methods_connector*`, `methods_tools.py`,
`methods_images.py`, `methods_onboarding.py`, `methods_plugin_catalog.py`,
`methods_complete.py`, `methods_browser.py`, `contracts/`, plus
`gateway/session_presence.py`/`session_cron.py`).

This slice adds bounded, deterministic implementations for the slice-2 families while preserving
existing RPC envelopes, error codes, replay, server-request and transport behavior. External
services are injectable seams with typed fail-closed defaults; no tests use network or sleeps.

## Implemented methods

- **Clipboard / attachments** (`crates/rpc/src/attachments.rs`): `clipboard.paste`
  (`ClipboardImageSource` seam), `image.attach`, `image.attach_bytes`, `image.detach`,
  `input.detect_drop`, `file.attach`, `pdf.attach` (`PdfRenderer` seam). Strict base64/data-URL
  decode with upstream caps (`25 MiB` images, `256 MiB` inline files, `50 MiB` / `25` pages PDFs),
  magic-byte sniffing, profile `images/` + `attachments/` staging, workspace-relative `@file:`
  refs, `attachments.storage: workspace`, collision-safe exclusive writes (no symlink following),
  and image dimension/token-estimate metadata.
- **Projects** (`crates/rpc/src/projects.rs`): `projects.list/get/create/update/archive/delete`,
  `add_folder/remove_folder/set_primary/set_active/for_cwd/discover_repos/record_repos/tree/
  project_sessions`. Uses the shared `hermes_tools::desktop_project` `projects.db` store and
  read-only `hermes_sqlite::workspace_roots::project_tree_sessions`; git metadata probes read
  `.git` (worktree `commondir` folded) without subprocesses; repo policy/cache handling matches
  upstream `repo_scan_*` and short/long discovery policy keys.
- **I18n** (`crates/rpc/src/i18n.rs`): `i18n.languages`, `i18n.catalog` over the upstream bundled
  language table, `<profile>/locales/*.yaml` overlays, and enabled local plugin locale packs
  (`provides_locales` + `locales/`), flattened dotted messages and `core`/`tui`/`desktop` surfaces.
- **Onboarding** (`crates/rpc/src/onboarding.rs`): `onboarding.state`, `set_run`, `start`, `skip`
  reading/writing `onboarding.run`/`step`/`seen.profile_build_offered` in profile config and
  reusing `setup_beat` record files; `eligible` reuses the provider-readiness probe.
- **Shell / process / runtime** (`crates/rpc/src/shell.rs`): `shell.exec` (shared terminal
  hardline/dangerous guard, scrubbed child env, 30 s timeout, force redaction, configurable cwd via
  profile root, `ShellExecutor` seam), `process.list/kill/stop` (new default `TurnRunner`
  process-registry methods implemented by `ProfileBackend`), `runtime.describe` (canonical
  capabilities, session_create descriptor, resolved skin).
- **Voice / wake** (`crates/rpc/src/voice.rs`): `voice.toggle/record/tts`, `wake.start/stop/pause/
  resume/status/feed` with runtime state, persisted `wake_word.enabled` only on explicit
  `persist`, one wake owner per connection, client-capture PCM validation, and injectable
  `VoiceBackend` seam (default fails record/TTS closed and reports wake unavailable).
- **Display** (`crates/rpc/src/display.rs`): `display.status/thumbnail/start/stop/observe/install/
  switchSandboxImage/lease.acquire/lease.release` with injectable `DisplayBackend`, takeover lease
  epoch/holder, per-connection minted viewer ids + 12-hex viewer hash, single-use ticket strings,
  human-control thumbnail suppression and `display.lease` broadcasts.
- **Connectors** (`crates/rpc/src/connectors.rs`): `connectors.list/connect/catalog/accounts/
  accounts.remove/accounts.rename/policy.get/policy.set/tools/operation.status/operation.wake`
  and `connection.respond` with owner/params/answer validation, upstream refusal envelopes
  (`4000/4001/4002/4004/4031/4032/5034`), and injectable `ConnectorRegistry` seam (default
  fail-closed).
- **Billing** (`crates/rpc/src/billing.rs`, `billing_portal.rs`): `billing.state/step_up/charge/charge_status/
  auto_reload/keep_going_on_credits`, `subscription.state/preview/change/resume/upgrade`,
  `usage.bars` — fail-open structured envelopes, upstream invalid-request messages, idempotency
  key echo, injectable `BillingBackend`; the default `ProfileBillingBackend` reads Portal
  billing/subscription state through `BillingPortal` and attaches normalized account snapshot
  `usage`/`plan_usage` (`crates/rpc/tests/billing_profile_depth.rs`).
- **Cron** (`crates/rpc/src/cron.rs`): `cron.manage` over `hermes_tools::cronjob_manage` plus
  canonical `cron.submit/status/cancel/recover` backed by `gateway_admissions` and `state_meta`
  request projection (deterministic session ids, idempotent retries, `missing`/`admission_conflict`
  recovery semantics).
- **Plugins** (`crates/rpc/src/plugins.rs`): `plugins.list`, `plugins.manage` (list/toggle/remove/
  settings/onboarding/presence/auto_update/update_all/check; install/update/inspect/desktop
  fail closed with `4019`/`5026`), `plugins.catalog.lookup` over local `plugin-catalog/*.yaml`
  + `removed.yaml`.
- **Model keys / browser / activity** (`crates/rpc/src/model_keys.rs`, `crates/rpc/src/browser.rs`,
  `crates/rpc/src/server.rs`): `model.save_key` (profile `.env` + refreshed inventory row),
  `model.disconnect` (env + `auth.json` provider/pool clearing), `browser.manage` (CDP URL
  validation/normalization + `BrowserController` seam), `client.activity` (contract validation,
  no-op presence storage).

## Verification

- `crates/rpc/tests/slice2_local_stores.rs`: projects CRUD/repos/tree, i18n overlays/plugin packs,
  onboarding lifecycle, plugins toggle/settings/remove/catalog lookup, cron manage + submission
  admission/recover.
- `crates/rpc/tests/slice2_runtime_seams.rs`: clipboard/image/file/pdf attachments, shell/process/
  runtime.describe, voice/wake ownership, display lease/viewer/thumbnail/install, connectors
  default refusals + injected registry, billing envelopes + injected backend, browser/client
  activity/model key save-disconnect.

## Known bounded gaps

See `crates/rpc/GAPS.md` ("Slice 2 bounded implementation notes" and "Unported upstream methods")
for the detailed remaining gaps and the remaining 102 contract-listed methods.
