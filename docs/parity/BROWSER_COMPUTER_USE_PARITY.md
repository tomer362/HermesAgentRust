# Browser CDP and computer-use tools — parity scope and remaining gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/browser_cdp_tool.py`, `tools/browser_use_cli.py`, `tools/browser_dialog_tool.py`,
`tools/browser_vault_tool.py`, `tools/browser_url_policy.py`, `tools/computer_use_tool.py`,
`tools/computer_use/*`, `browser/*`, `agent/vault_store.py`, `utils/url_safety.py` and the
`browser`, `browser-cdp`, `browser-use`, `computer_use` toolsets.

This branch adds a bounded model-facing browser/desktop slice backed by a real `ws://`/`wss://`
CDP WebSocket client (with HTTP CONNECT proxy support) and an injectable computer-use backend,
with deterministic loopback fake-CDP/fake-driver/fake-process tests.

## Implemented

- **Config parsing** (`crates/config/src/browser.rs`): permissive `browser.*` settings
  (`inactivity_timeout`, `command_timeout`, `headed`, `allow_private_urls`, `engine`,
  `executable_path`, `user_data_dir`, `chromium_args`, `auto_local_for_private_urls`,
  `cdp_url`, real-profile keys, `dialog_policy`, `dialog_timeout_s`) and `computer_use.*`
  settings (`cua_telemetry`, `autostart`, `native_wayland`, `max_image_dimension`,
  `capture_after_mode`, `ax_max_elements`, `permission_mode`, `capability_manifest`,
  `allow_unsigned_driver`). Unknown/wrong-typed values fall back to upstream defaults;
  `engine: chrome` normalizes to `auto`; `permission_mode: unrestricted` falls back to
  `standard`.
- **CDP WebSocket client** (`crates/tools/src/browser/cdp.rs`): pure-Tokio RFC 6455 client
  (handshake accept-key SHA-1, masked frames, fragmentation, ping/pong/close, bounded
  frames), multiplexed request ids, ignored out-of-order events, target session attachment
  via `Target.attachToTarget(flatten=true)`, per-call timeouts and `CancellationToken`
  cancellation. Endpoint resolution (`browser/mod.rs`) accepts full `ws://.../devtools/browser/...`,
  passes through explicit ws paths, and resolves bare `ws://host:port` / `http(s)://` roots
  via `/json/version`. CDP URLs and error echoes mask gateway path tokens, query/userinfo
  credentials, and CDP results redact text while preserving protocol-declared opaque base64
  paths (`Page.captureScreenshot.data`, `Page.printToPDF.data`, flagged `body`/`data`, etc.).
- **URL/SSRF/credential/website policy** (`crates/tools/src/browser/policy.rs`): shared
  checks for `browser_cdp` method parameters (`Page.navigate`, `Target.createTarget`,
  `Runtime.evaluate` expression and every non-text-input/non-fetching CDP param URL),
  `browser_exec` helper scripts and `new_tab`/`goto_url`. Unconditional cloud-metadata floor
  (hostnames, link-local IMDS, IPv4/IPv6 metadata, numeric IPv4 spellings, scheme-relative
  literals), private/internal/loopback blocking via `is_safe_url` unless
  `browser.allow_private_urls` / `security.allow_private_urls` / `HERMES_ALLOW_PRIVATE_URLS`
  opts in, secret-in-URL refusal (raw and percent-decoded), website blocklist reuse, and
  non-http scheme refusal for navigation.
- **Tools** (`registry.rs`, `dispatcher.rs`, `browser/mod.rs`, `computer_use.rs`):
  - `browser_cdp` (`browser-cdp`, External, config-gated on a CDP URL): raw CDP call with
    target/frame attachment, redacted result, timeout clamp 1–300s.
  - `browser_dialog` (`browser-cdp`, config-gated): persistent CDP supervisor captures
    `Page.javascriptDialogOpening`, applies `auto_accept` / `auto_dismiss` / `must_respond`
    policy, queues pending dialogs with timeout auto-dismiss, and answers
    accept/dismiss/prompt_text/dialog_id selection via `Page.handleJavaScriptDialog`.
  - `browser_exec` (`browser-use`, always offered, runtime endpoint check): bounded helper
    interpreter over CDP (`new_tab`, `goto_url`, `wait_for_load`, `page_info`, `js`,
    `fill_input`, `click_at_xy`, `capture_screenshot`, `cdp`, `print`), per-session target
    persistence, request timeout and cancellation; screenshot writes under the profile's
    browser workspace.
  - `browser_vault` (`browser`, config/vault-gated): profile-scoped 0600 local vault with
    opaque handles; `list` never returns secrets; `fill` requires exact normalized origin
    match, re-asserts `window.location.origin` inside the page script, sends secrets only
    over the CDP WebSocket, and returns only `{success, kind, origin, filled_fields,
    identifier_filled}`. `save_login`/`enter_code`/`unlock` fail closed with typed
    prompt/unsupported errors.
  - `computer_use` (`computer_use`, External for destructive actions / ReplaySafe for
    capture/wait/list): full action schema (`capture`, clicks, drag, scroll, type, key,
    set_value, wait, list_apps/list_windows, focus_app), injectable
    `ComputerUseBackend` + `FakeComputerUseBackend`, hard-blocked destructive key combos
    (canonicalized `+`/`-`, aliases), dangerous typed shell patterns, foreground-only
    `bring_to_front`, sticky-target `app=` mismatch guard, capture_after, and verdict
    shaping. Approval metadata scopes rules as `cua:<action>:<background|foreground>` (plus
    `:raise` for `focus_app`), separating foreground focus changes; destructive input uses
    the port's approval bypass/unattended-mode resolution and fails closed otherwise.
- **Toolsets/CLI**: added `browser`, `browser-cdp`, `browser-use`, `computer_use` toolsets to
  the registry, `hermes tools` labels/list/enable/disable, and `--toolset` possible values.
  Existing toolsets and default CLI/API-server toolset lists are unchanged.
- **Tests**: unit + loopback fake-CDP tests in `browser/cdp.rs`, `browser/policy.rs`,
  `browser/vault.rs`, `browser/mod.rs`, `computer_use.rs`, config parser tests in
  `crates/config/src/browser.rs`, and registry/config/effect/approval/fake-backend tests in
  `crates/tools/tests/browser_computer_use.rs`.

- **Launcher/backend seams** (`crates/tools/src/browser/launch.rs`, `overrides.rs`,
  `cloud.rs`): pure Chromium argv builder (base flags, packaged-only/macOS flags,
  `--disable-features=` merging, sandbox-bypass host policy), Chromium/Lightpanda executable
  discovery, cross-platform process spawner with detached process group/log redirection,
  `DevToolsActivePort` parsing, bounded readiness wait with cleanup on failure, per-profile
  launch records and parent-first stop/kill cleanup. Live `/browser connect` override registry is
  profile-scoped with generation counters and wins over `BROWSER_CDP_URL`/`browser.cdp_url`;
  `/browser connect|disconnect|status` is wired into interactive CLI, `hermes browser
  connect|disconnect|status` persists/clears `browser.cdp_url`, and dashboard routes
  `GET /api/tools/browser/status`, `POST /api/tools/browser/connect|disconnect` and
  `GET /api/tools/computer-use/status` are authenticated by the existing dashboard gate.
  Cloud browser seams implement Browserbase (including 402 keepAlive/proxies fallback),
  Browser Use (`nous` normalization) and Firecrawl request/response shapes plus release calls
  over an injectable `CloudApi`/`FakeCloudApi`; `browser.cloud_provider` is parsed/schema-listed.
- **CDP WSS/TLS/proxy** (`browser/cdp.rs`): `wss://` endpoints via rustls + webpki roots (strict
  certificate verification, no downgrade), HTTP CONNECT proxy for non-loopback targets honoring
  `HTTP(S)_PROXY`/`ALL_PROXY`/`NO_PROXY` (loopback always bypassed, Basic proxy auth), tested
  through a loopback CONNECT tunnel fake CDP server.
- **`browser_exec` harness** (`browser/harness.rs`): workspace `.hermes-session.json` target
  persistence validated against `Target.getTargets` on a fresh `Browser`, allowlisted
  `import`/`from ... import` statements (bounded no-op; unknown modules refused), simple
  variable assignments and `+ - * / %`/`len`/`str`/`int` expressions, and `capture_screenshot`
  PNG downscaling (`max_dimension`) + optional base64 `data:` attachment via the crate's
  pure-Rust image codec (undecodable bytes pass through to the path without failing).
- **`computer_use` cua-driver seams** (`computer_use/{driver,mcp,permissions}.rs`): manifest
  0.20 runtime-contract check (`binary_version`, `mcp_invocation`, required verb flags) with
  `HERMES_CUA_DRIVER_CMD`/PATH resolution and secret-stripped child env; JSON-RPC 2.0 MCP stdio
  transport + injectable `FakeMcpTransport`; `CuaDriverMcpBackend` mapping capture/clicks/drag/
  scroll/type/key/set_value/focus/list and structured verdicts to `ComputerUseBackend`;
  macOS TCC + doctor readiness payload, stale-TCC hint, and bounded permission-mode/capability
  manifest validation; `hermes computer-use status` / `permissions status` (`--json`).
  The default `ComputerUse::new` still fails closed; hosts/tests inject a backend.
- **Desktop host bridge** (`crates/tools/src/desktop_host.rs`, see
  `AUXILIARY_TOOLS_PARITY.md`): in-process `DesktopHost`/`DesktopHostBackend` emitter/request
  bridge backs `read_terminal` (`terminal.read`) and `close_terminal` (`terminal.close`)
  desktop tools; desktop toolset details live in the auxiliary-tools parity note.
- **Config/doctor**: `browser.cloud_provider` in parser/schema/defaults; `hermes doctor --live`
  probes the configured/live CDP endpoint (or `HERMES_DOCTOR_LIVE_BROWSER_URL`) for
  `/json/version` or a full DevTools socket instead of always skipping.

### Extension: launcher holder leases, OOPIF routing, real-profile snapshots, vault managers and CUA doctor/daemon

- **Launcher holder leases** (`crates/tools/src/browser/holders.rs`,
  `browser/launch.rs`): upstream `browser/launcher_holders.py` port with per-record lease files
  (`<stem>@<pid><ns-tag>.lease`), Linux PID-namespace/boot identity and tag, injectable
  `ProcessProbe` (`kill(pid,0)` + `/proc/<pid>/stat` start ticks on Linux, `ps lstart` hash
  fallback on other Unix, Windows liveness fallback), dead/recycled-PID/earlier-browser lease
  reaping under the records directory's cross-process `FileLock`, foreign-namespace leases kept
  live but never selected as successors, and handover of `owner_pid`/`owner_start_time` in the
  launch record. Chromium/Lightpanda launches stamp `start_time` + owner fields and write a
  self lease; `LaunchedBrowser::stop()` (and injectable `stop_with_probe`) hands the record to a
  live in-namespace successor instead of killing a shared-profile browser, and only stops when
  the caller was the last holder. Deterministic fake-probe tests cover lease naming, reaping,
  successor selection, handover and the launch stop path.
- **OOPIF / live supervisor routing** (`crates/tools/src/browser/frames.rs`,
  `browser/mod.rs`): upstream `browser/supervisor_frames.py` `FrameTracker` maintains the page
  frame tree from `Page.frameAttached`/`frameNavigated`/`frameDetached` and
  `Target.attachedToTarget`/`detachedFromTarget` (including document-generation tracking,
  swap/remove detach semantics, OOPIF child session ids, node cap of 30 and OOPIF depth cap of
  2). The dialog supervisor enables `Page`/`Runtime`/nested `Target.setAutoAttach` on the page
  and on attached iframe/worker child sessions, applies frame events and wakes waiters via a
  `Notify`. `browser_cdp(frame_id=...)` now routes through the supervisor's live WebSocket on the
  child CDP session (bounded notification wait instead of a fixed sleep), returns
  `{frame_id, session_id, result}` with the existing redaction, and reports upstream-style
  missing/non-OOPIF errors; `target_id` keeps the stateless attach path. Pure event tests plus a
  loopback fake-CDP OOPIF routing test are included.
- **Real-profile snapshot/consent seam** (`crates/tools/src/browser/real_profile.rs`,
  `browser/mod.rs`): default-browser classification tables for Windows ProgId/Linux desktop/
  Darwin bundle ids (pre-release channels checked first → `UNSUPPORTED_CHANNEL`), macOS
  LaunchServices `LSHandlers` https handler parser (strips `LSHandlerPreferredVersions`),
  platform profile-dir resolution (native/snap/Flatpak), consent/copy-dir paths,
  `last_used`/`browser.real_profile_pin` selection (pin fails closed), snapshot ignore/refresh
  rules, owner-only file/dir permissions, `Local State` normalization for the copy's `Default`
  profile, completion marker/rebuild-on-partial-copy, lock-aware snapshot reuse or
  `[profile-locked]` error, fallback/error notes, cleanup on consent-off, decryption-free
  `Login Data` metadata reads (origin/username only) and `status_snapshot` real-profile store
  summary. The actual real-profile browser launch and process-tree `close-profile` remain stubs.
- **Vault external-manager integration** (`crates/tools/src/browser/vault.rs`,
  `browser/mod.rs`): `browser_vault` list/fill/enter_code now dispatch through
  `hermes_config::vault::backends::VaultRuntime`, so local encrypted items and enabled,
  unlocked 1Password/Bitwarden handles share the same origin guard before secret resolution;
  locked managers return typed `vault_locked` errors, external TOTP codes come from
  `resolve_otp`, and secrets stay registered/redacted. `Browser::with_vault_runtime` injects an
  explicit runtime (with a fake CLI `CommandRunner` in tests) and a loopback test fills an
  unlocked Bitwarden login without exposing the password.
- **Cloud session lifecycle** (`crates/tools/src/browser/cloud.rs`): provider-authoritative
  ISO-8601 expiry parsing (`Z`, offset, naive UTC; malformed ignored), `session_has_expired`,
  and a per-task `CloudSessionLifecycle` seam that reuses a live cached session without provider
  calls, releases/rotates an expired one, exposes `current/expire/release/forget`, and returns
  `None` for `local` providers. Deterministic `FakeCloudApi` tests cover reuse, expiry, rotation,
  local mode and release.
- **CUA daemon/doctor and grant seams** (`crates/tools/src/computer_use/daemon.rs`,
  `doctor.rs`, `permissions.rs`, `crates/cli/src/computer_use_cmd.rs`): private embedded daemon
  `serve` argument builder (bounded/unrestricted validation, manifest forwarding), CuaDriver.app
  identity/signature parsing and validation (official team ids or explicit
  `allow_unsigned_driver`), LaunchServices spawn argv, and `cua-driver status` socket liveness
  probe. `hermes computer-use doctor [--include CHECK] [--skip CHECK] [--json]` drives the stdio
  MCP `initialize` + `health_report` path through an injectable transport, falls back to the
  composite `check_permissions`/`list_apps`/CLI probes on denied/non-schema reports, applies
  stale-TCC, zero-display capture, pruned Linux daemon-unit exec-target and dead-daemon liveness
  guards, reports Hermes identity/version mismatch and CLI-process Wayland context, renders text
  (optional ANSI) or the additive JSON envelope, and exits 0/1/2. `permissions grant` invokes the
  driver through the injectable runner (exit 64 off macOS, 2 when missing). Unit tests plus a
  CLI integration test with a fake `cua-driver mcp` script cover both commands.

### Extension: real-profile launch/close/export-signins, process-tree close and cloud browser_exec wiring

- **Real-profile executable resolution and default detection** (`crates/tools/src/browser/real_profile.rs`):
  `chromium_executable` resolves the user's REAL binary per platform (Darwin app bundle paths,
  Windows `PROGRAMFILES`/`PROGRAMFILES(X86)`/`LOCALAPPDATA` install tables, Linux PATH lookup then
  known absolute paths, stable keys only), `host_platform` names the host key, `RealProfileEnv`
  carries program-files/PATH inputs, and Windows default-browser detection falls back to the
  `UserChoiceLatest\ProgId` then `UserChoice` registry query parsed by `parse_reg_progid`
  (pre-release channels still fail closed via `UNSUPPORTED_CHANNEL`). `REAL_PROFILE_EXTRA_FLAGS`
  adds the unattended flags and disables Chrome's per-user-data-dir Keychain key protection.
- **Real-profile launch** (`crates/tools/src/browser/real_profile_lifecycle.rs`): injectable
  `RealProfileRuntime`/`SystemRealProfileRuntime` (platform, home key, default detection, source
  root, executable, lock probe, live cookie count) drives `real_profile_cdp`/`real_profile_cdp_with`.
  Consent off cleans the snapshot store and returns `None`; `browser.engine=lightpanda`,
  pre-release/non-Chromium defaults, missing binary and locked profiles fail closed with the
  upstream messages (locked adds the `close-profile` hint). A per-profile launch lock serializes
  snapshot+launch; a live launch record (`launch::live_launch_record`, PID + start-time matched)
  is attached to without re-snapshotting, while stale/recycled records fall through. The snapshot
  overlay runs under the lock into `browser-profile/<browser>`, and `launch_chromium` spawns the
  user's real binary headless on the copy (`packaged=false`: no `--password-store=basic` or
  `--use-mock-keychain`, no sandbox bypass, merged `--disable-features`). Persistent snapshot
  cookies are counted from the SQLite `Cookies` DB; after readiness the live jar is read over CDP
  (`Storage.getCookies`) and if fewer than 10% survived, the snapshot marker is dropped, the
  browser is stopped and the launch returns the signed-out error.
- **`close-profile`** (`crates/tools/src/browser/real_profile_lifecycle.rs`,
  `crates/cli/src/browser_cmd.rs`): `ProcessEntry`/`process_holds_profile` bind a
  Chromium-family browser binary to the exact normalized `--user-data-dir` (path boundary, not
  prefix), `process_tree_pids` expands descendants, and `close_browser_holding_profile_with`
  runs over the injectable `ProfileProcessSystem` (terminate, bounded wait with `min(timeout, 8s)`,
  kill fallback, bounded 3s wait, profile-lock release wait). Production
  `SystemProfileProcessSystem` uses `ps`/`kill` on Unix (raw command lines preserving paths with
  spaces) and PowerShell `Get-CimInstance`/`taskkill` on Windows; other targets report no
  processes (fail closed). `hermes browser close-profile [--browser KEY]` resolves the default /
  override browser, data dir and configured pin, prints the upstream success/error lines and
  exits 1 on failure.
- **`export-signins`** (`crates/tools/src/browser/real_profile_lifecycle.rs`,
  `crates/cli/src/browser_cmd.rs`): re-checks consent through `real_profile_cdp_with`, reads
  `Storage.getCookies` over CDP, keeps only Electron's portable field subset
  (`SIGNIN_COOKIE_FIELDS`), skips partitioned (CHIPS) and nameless/domainless cookies, and
  returns `{status: disabled|error|ok, cookies, skipped}`; the launched browser is stopped before
  returning (attached survivors are left running). `hermes browser export-signins --json` refuses
  a TTY or missing `--json` with exit 2, prints the compact JSON line, and exits 1 on error.
- **Cloud session wiring for `browser_exec`** (`crates/tools/src/browser/{mod,cloud}.rs`):
  `Browser::with_cloud_api` injects a `CloudApi` (production defaults to `ReqwestCloudApi`) and
  owns a `CloudSessionLifecycle`. Endpoint resolution keeps configured/live CDP overrides first;
  when none is set, `CloudSessionLifecycle::ensure` runs on a blocking task (task id from the
  `browser_exec` session name, else `"browser"`) and its `cdp_url` serves the tool (cached live
  sessions reuse without provider calls; expiry releases/rotates). `Browser::release_cloud_session`
  and a best-effort drop-time release tear the session down; local/no-provider profiles keep the
  existing missing-endpoint error with zero provider requests.
- **Tests**: `crates/tools/src/browser/real_profile_lifecycle.rs` (17 tests: launch argv/copy/
  flags/cookie-survival, purged copy marker+stop, zero-persistent-cookie skip, attach and stale
  recycled record handling, consent cleanup, lightpanda/channel fail-closed, locked-profile hint,
  cookie-epoch counting, matcher identity/boundary, ps parser with spaces, close tree/kill
  fallback/lock release/missing/lingering, portable cookie filtering, loopback CDP export success/
  read-error/disabled, render), `crates/tools/src/browser/real_profile.rs` (executable platform
  tables, reg ProgId parser), `crates/tools/src/browser/mod.rs` loopback (cloud session create/
  reuse/release through `browser_exec`, no-provider error), and
  `crates/cli/tests/browser_computer_use_cli.rs` (export TTY refusal/disabled envelope,
  close-profile unresolvable/missing-holder paths).

### Extension: real-profile session/autofill/backup, vault save-login/lease/tab selection, dialog archive, private-page guard and CUA daemon/tokens/parse/dedup/install

- **Real-profile session launch + fresh fallback** (`crates/tools/src/browser/session_launch.rs`,
  `browser/mod.rs`): `SessionBrowserLauncher` injects real-profile + fresh local browser
  launches (`SystemSessionLauncher` uses `real_profile_cdp` and `launch_chromium` /
  `launch_lightpanda`; tests/`Browser::with_session_launcher` use a fake with no process
  spawn). When no configured/live CDP or cloud session serves `browser_exec` and
  `browser.use_real_profile` is on, the session layer launches the consented real profile once
  and reuses its endpoint across sessions; on failure it launches a fresh local browser and
  returns the upstream `real_profile_unavailable` note on the first result (dropping it after
  delivery). Local launch keepalives are stopped on `Browser` drop. Consent-off profiles keep
  the existing missing-endpoint behavior.
- **Real-profile saved logins + autofill resolution** (`crates/tools/src/browser/real_profile_logins.rs`,
  `browser/vault.rs`): `resolve_login_password(_with)` opens the saved sign-in URL in a fresh
  tab over CDP, polls for the sign-in form, dispatches a trusted pointer click, polls for
  Chrome's PasswordAutofillAgent fill and reads password/username/origin in one evaluate;
  refuses redirected origins and username mismatches (including the blank-username identity),
  always closes the tab, and has injectable deadlines/cancellation plus loopback fake-CDP
  tests. `browser_vault` lists read-only `browser:<saved-url>\x1f<username>` handles from the
  consented snapshot's plaintext `Login Data` metadata (only with `browser.use_real_profile`),
  guards their origin like every vault fill, resolves through the real-profile browser, and
  re-fills through the guarded login path; `enter_code` reports `no_otp` for them.
- **SQLite online-backup auth snapshots** (`crates/tools/src/browser/real_profile.rs`):
  `copy_auth_file(_with)` uses SQLite's online-backup API (256-page steps, progress/deadline
  callback, injectable clock/pause) for `Cookies` / `Login Data` / `Login Data For Account` /
  `Web Data`, writes into a private temp file, drops stale destination `-wal`/`-shm` sidecars,
  and never raw-copies a locked database. Session-cookie DBs fail closed with the upstream
  named lock/progress messages; optional password/autofill DBs get the 0.5s best-effort
  budget and are skipped when locked. Committed WAL rows survive; non-SQLite placeholder files
  retain the private atomic copy path.
- **`browser_vault` prompt/lease/tab completion** (`crates/tools/src/browser/vault.rs`):
  `save_login` now uses a masked `VaultPromptSurface::save_login(origin, host)` answer,
  classifies email/phone/username identifiers, stores a local encrypted login bound to the
  current page origin and fills it immediately (no value in the result); a new default
  `VaultPromptSurface::human_lease` seam fences fills/enter_code/save_login before any
  secret-bearing script with typed `human_has_control`; and vault fills attach the open page
  tab whose origin matches the item's bound origins (detaching non-matching tabs) instead of
  relying only on the first tab.
- **`browser_cdp` private-page fail-closed guard + dialog archive**
  (`crates/tools/src/browser/{policy,mod}.rs`): raw CDP methods outside the safe tab/allowlist
  now probe `Target.getTargets` on the same endpoint and fail closed when the target list
  cannot be read or when a browser-level/worker/iframe call could reach a private page (an
  explicit public page target still passes; originless browser pages are ignored in the page
  scan; `allow_private_urls` opts out). The dialog supervisor now keeps the upstream
  `recent_dialogs` ring buffer (max 20) with `closed_by` = `agent` / `auto_policy` /
  `watchdog` / `remote`, archives auto-policy dialogs before answering so the page's closed
  event cannot double-archive, matches `Page.javascriptDialogClosed` to retire pending dialogs
  as remote, and surfaces `recent_dialogs` (plus `default_prompt`) in `browser_dialog` results.
- **Computer-use driver/daemon/capture depth** (`crates/tools/src/computer_use/{daemon,mcp,parse,mod,driver}.rs`,
  `crates/cli/src/computer_use_cmd.rs`): `EmbeddedDaemon` models the private cua-driver daemon
  (validated config/serve args, LaunchServices spawn command on macOS, sanitized env +
  permission/bypass flags, injectable `DaemonSpawner`/`DaemonProcess`/`DriverRunner`/sleep
  start readiness loop with early-exit stderr reporting, MCP proxy invocation and
  stop/kill/socket-reap cleanup). `CuaDriverMcpBackend` discovers per-tool capabilities and
  input schemas from `tools/list` when advertised, parses `element_token`s and attaches them
  to element-index actions (honoring token-only strict schemas and refusing stale tokenless
  indices), and falls back to AX-tree Markdown parsing (`parse_elements_from_tree` with all
  upstream line forms/label precedence and `AXWindow` title fallback) when structured
  elements are absent. `ComputerUse` deduplicates byte-identical repeated screenshots per
  target with `screen_unchanged` + bounded omission streak and a reset hook. `hermes
  computer-use install` now validates an explicit override or existing driver against the
  0.20 runtime contract and, on macOS, validates/registers the signed `CuaDriver.app` (PM
  package acquisition itself remains external).
- **Tests**: `crates/tools/src/browser/real_profile.rs` (WAL online-backup, locked timeout
  without raw copy, error messages), `browser/real_profile_logins.rs` (pure origin/account
  checks + loopback autofill success/redirect refusal/timeout/cleanup), `browser/policy.rs`
  (private-page fail-closed matrix), `browser/vault.rs` (browser handle/snapshot metadata),
  `browser/mod.rs` loopback (real-profile launch reuse, fresh fallback note-once, both-fail
  error, private-page guard, dialog auto-policy/remote archive, vault save_login prompt,
  tab selection + human lease, browser-profile handle fail-closed), `computer_use/daemon.rs`
  (spawn/ready/proxy/reap, early exit, timeout kill), `computer_use/mcp.rs` (capability
  discovery/token-only/stale element, Markdown fallback), `computer_use/parse.rs`,
  `computer_use/mod.rs` (screenshot dedup streak/reset) and `computer_use/driver.rs` (install
  validation/override/macOS app bundle), plus updated CLI integration tests.

## Remaining gaps

- **Browser launcher/backends**: launcher seams, holder leases/handover, Lightpanda
  `--http-cache-dir` help-probe gating and orphan reaper, doctor `--live` `DevToolsActivePort`
  harvesting, hybrid local sidecar routing for private URLs under a cloud provider
  (`browser.auto_local_for_private_urls`, reusing the sidecar launch), and on-demand refresh of a
  closed/expired cloud session when a CDP connect fails are implemented with deterministic seams.
  Still unported: general consent-off fresh local Chromium/Lightpanda auto-launch (consent-off
  profiles without an endpoint still report the missing endpoint unless a cloud provider or
  sidecar applies), auto-install PM Chromium, launching a local debug browser from `/browser
  connect` when the default port is unreachable, and managed Nous gateway auth/idempotency keys.
  Proxy support is HTTP CONNECT only (no TLS-to-proxy, system proxy discovery or client certs);
  Browser Use Python harness/daemon and `BU_*` env contract are absent. Lightpanda's orphan reaper
  treats records owned by the current process as live (it has no global tracked-server registry).
- **Real profile**: snapshot/classification/Local-State/login-metadata seams, SQLite
  online-backup for auth DBs, the real-binary launch seam, cookie-survival verification,
  session-layer real-profile launch with fresh fallback + `real_profile_unavailable` note,
  autofill-based saved-password resolution over the real-profile seam (also exposed as
  read-only `browser:` vault handles), `hermes browser close-profile` process-tree close and
  `hermes browser export-signins --json` cookie pipe are implemented and tested. Still
  unported: host-side integration of `export-signins` into the Desktop process, automatic
  snapshot refresh from the vault listing path (listing reads the existing snapshot; fills
  launch/refresh), and Windows autostart repair during `computer-use install`.
- **`browser_exec`**: still a bounded line-oriented subset (no embedded Python/daemon): target
  persistence is a workspace manifest (targets are shared across processes by session name,
  which is weaker than daemon-private sessions); imports are allowlisted no-ops and expressions
  cover only simple literals/variables/basic operators; screenshots use the pure-Rust PNG/BMP
  codec (other raster formats pass through unresized) and attach as JSON data URLs rather than
  native multimodal content blocks.
- **`browser_cdp`**: `frame_id` routes OOPIFs through the live supervisor child session and
  non-allowlisted methods now run the fail-closed private-page target probe; CDP event
  streaming beyond the dialog/frame supervisor and cloud signed-URL refresh remain absent.
- **`browser_dialog`**: the supervisor captures lazy/queued events during attach, archives
  auto-policy/watchdog/remote/agent dialogs in the 20-entry `recent_dialogs` ring buffer and
  exposes it in tool results; the OOPIF dialog bridge magic-host Fetch interception and
  explicit page-side probe for a dialog already open before `Page.enable` are still absent.
- **`browser_vault`**: encrypted local store plus unlocked external managers through the shared
  `VaultRuntime`, masked `save_login`, payment confirmation, address/card fills, matching-tab
  origin selection, human-lease admission/write checks with lease-epoch discard of in-flight
  fill/save_login/enter_code results, and read-only `browser:` saved-login handles are
  implemented; preview/plugin page backends, the interactive add wizard, and external-manager
  unlocks performed in another process transferring to the tool's fresh runtime remain unported.
  Saved-login CLI flows beyond `hermes vault add/list/rm` remain upstream-only.
- **`computer_use`**: cua-driver stdio MCP transport, capability discovery + element-token
  attach/stale refusal, AX-tree Markdown fallback, screenshot dedup/reset, capture persistence
  under the owner-only profile cache with `max_image_dimension` downscaling through the pure-Rust
  codec, cursor-overlay policy (`computer_use.no_overlay` auto/explicit) with a `--no-overlay`
  driver help probe and embedded-daemon serve-arg forwarding, daemon-ish spawn/ready/proxy/reap
  lifecycle with injectable process seams, `doctor` and `permissions grant` exist, and `install`
  validates an existing/override driver plus macOS app bundle identity/registration; PM package
  acquisition, actually wiring the embedded daemon into the default MCP backend for
  `bounded`/`unrestricted` modes, plugin backend registry, Windows autostart repair and some
  platform display/wayland doctor checks remain unported. The default backend still fails
  closed; hosts/tests inject `CuaDriverMcpBackend` or a fake backend.
- **Config/CLI surfaces**: `hermes tools` now has a numbered interactive picker for the
  port-supported providers (see `docs/parity/TOOLS_CONFIG_UI_PARITY.md`); `browser.connect`
  CLI/slash/dashboard commands, `computer-use status`, `computer-use install`, `computer-use
  doctor` and `permissions grant` exist, while browser package downloads, static
  browser/computer-use config validation beyond the schema, and saved-login CLI flows remain
  upstream-only.

## Added / moved / deleted files (depth-4 extension)

Added:
- `crates/tools/src/browser/real_profile_logins.rs`
- `crates/tools/src/browser/session_launch.rs`
- `crates/tools/src/computer_use/parse.rs`

Modified (narrow central edits): `crates/tools/src/browser/{mod,policy,real_profile,vault}.rs`,
`crates/tools/src/computer_use/{mod,daemon,driver,mcp}.rs`,
`crates/cli/src/computer_use_cmd.rs`, `crates/cli/tests/browser_computer_use_cli.rs`,
`crates/tools/tests/browser_computer_use.rs` and this document. No files were moved or deleted
and no `PORT_SPEC` file was edited.

## Added / moved / deleted files (latest extension)

- **Browser launcher/backends**: launcher seams plus holder leases/handover exist, and
  `browser_exec` now resolves cloud provider sessions through `CloudSessionLifecycle` when no CDP
  endpoint is configured; it still does not auto-launch fresh local Chromium/Lightpanda or the
  consented real profile from the session layer (the real-profile launch seam is used by
  `export-signins`), auto-install PM Chromium, harvest `DevToolsActivePort` during doctor
  `--live`, on-demand retry a closed cloud session, or route private URLs to a hybrid local
  sidecar (`browser.auto_local_for_private_urls` sidecar creation is absent; managed Nous gateway
  auth/idempotency keys also remain unported). `/browser connect` validates/probes an existing
  endpoint but does not launch a local debug browser when the default port is unreachable. Proxy
  support is HTTP CONNECT only (no TLS-to-proxy, system proxy discovery or client certs);
  Lightpanda's `--http-cache-dir` support probe and orphan reaper are not ported. Browser Use
  Python harness/daemon and `BU_*` env contract are absent.
- **Real profile**: snapshot/classification/Local-State/login-metadata seams plus the real-binary
  launch seam, cookie-survival verification, `hermes browser close-profile` process-tree close
  and `hermes browser export-signins --json` cookie pipe are implemented and tested. Still
  unported: automatic real-profile launch from the `browser_exec` session layer (with fresh-browser
  fallback + `real_profile_unavailable` note), autofill-based saved-password resolution over the
  real-profile browser (`browser/real_profile_logins.py` resolve half), SQLite online-backup for
  auth DBs (snapshots still copy private files and rely on the injectable lock probe), and
  host-side integration of `export-signins` into the Desktop process.
- **`browser_exec`**: still a bounded line-oriented subset (no embedded Python/daemon): target
  persistence is a workspace manifest (targets are shared across processes by session name,
  which is weaker than daemon-private sessions); imports are allowlisted no-ops and expressions
  cover only simple literals/variables/basic operators; screenshots use the pure-Rust PNG/BMP
  codec (other raster formats pass through unresized) and attach as JSON data URLs rather than
  native multimodal content blocks.
- **`browser_cdp`**: `frame_id` now routes OOPIFs through the live supervisor child session,
  but cloud signed-URL refresh and CDP event streaming beyond the dialog/frame supervisor remain
  absent; private-page targeting guards for browser-level/worker calls do not yet probe the
  current target list fail-closed.
- **`browser_dialog`**: supervisor attaches lazily and best-effort (standard page targets only,
  no OOPIF dialog bridge magic-host XHR interception); already-open dialogs before supervisor
  attach are not replayed and auto-policy dialogs are not archived in the recent-dialogs ring
  buffer (frame tracking/OOPIF child setup is now present).
- **`browser_vault`**: local store is encrypted (ChaCha20-Poly1305/keychain) and list/fill/
  enter_code now include enabled unlocked external managers through an injected `VaultRuntime`;
  masked `save_login` prompts, interactive manager unlock inside the tool, payment/address field
  fills, focus-page tab selection, preview/plugin page backends, human-lease fencing and
  saved-login CLI commands are not ported. External-manager unlocks performed in another process
  do not transfer to the browser tool's fresh runtime.
- **`computer_use`**: cua-driver stdio MCP transport, backend mapping, daemon arg/signature/
  liveness seams, `doctor` (health_report + fallback probes + guards) and `permissions grant`
  exist, but `install`, actually spawning/reaping the private embedded daemon or Bot Desktop
  lease/autostart, capability element tokens/stale-element handling, AX tree Markdown fallback,
  screenshot dedup/persistence/downscaling, cursor overlay tuning, plugin backend registry and
  platform display checks remain unported. The default backend still fails closed; hosts/tests
  inject `CuaDriverMcpBackend` or a fake backend.
- **Config/CLI surfaces**: `hermes tools` now has a numbered interactive picker for the
  port-supported providers (see `docs/parity/TOOLS_CONFIG_UI_PARITY.md`); `browser.connect`
  CLI/slash/dashboard commands, `computer-use status`, `computer-use doctor` and `permissions
  grant` exist, while browser package downloads, `computer-use install`, static
  browser/computer-use config validation beyond the schema, and saved-login CLI flows remain
  upstream-only.

## Added / moved / deleted files (latest extension)

Added:
- `crates/tools/src/browser/holders.rs`
- `crates/tools/src/browser/frames.rs`
- `crates/tools/src/browser/real_profile.rs`
- `crates/tools/src/computer_use/daemon.rs`
- `crates/tools/src/computer_use/doctor.rs`

Modified (narrow central edits): `crates/tools/src/browser/{launch,mod,cloud,vault}.rs`,
`crates/tools/src/computer_use/{mod,permissions}.rs`, `crates/cli/src/computer_use_cmd.rs`,
`crates/cli/tests/browser_computer_use_cli.rs`, and this document. No files were moved or
deleted and no `PORT_SPEC` file was edited.

## Added / moved / deleted files (real-profile/cloud slice)

Added:
- `crates/tools/src/browser/real_profile_lifecycle.rs`

Modified (narrow central edits): `crates/tools/src/browser/{mod,launch,real_profile}.rs`,
`crates/cli/src/browser_cmd.rs`, `crates/cli/tests/browser_computer_use_cli.rs`, and this
document. No files were moved or deleted and no `PORT_SPEC` file was edited.

## Added / moved / deleted files (depth-5 extension)

Added:
- `crates/tools/src/browser/lightpanda.rs` — Lightpanda `--http-cache-dir` help probe and
  orphan reaper over injectable process/help seams.

Modified (narrow central edits):
- `crates/tools/src/browser/{mod,launch,cloud,policy,vault}.rs` — Lightpanda probe wiring,
  `DevToolsActivePort` harvest for doctor, cloud session `refresh` + connect-failure retry,
  hybrid local sidecar routing for private URLs, vault human-lease epoch discard.
- `crates/tools/src/computer_use/{mod,driver,daemon}.rs` — capture persistence/downscale and
  overlay policy/probe/flag.
- `crates/config/src/browser.rs` — `computer_use.no_overlay` parser.
- `crates/cli/src/doctor_live.rs`, `crates/cli/tests/doctor_cli.rs` — harvested CDP probe.
- `crates/tools/tests/browser_computer_use.rs` unchanged; `docs/parity/BROWSER_COMPUTER_USE_PARITY.md`
  updated. No files were moved or deleted and no `PORT_SPEC` file was edited.

Tests added in this extension: `browser/lightpanda.rs` (help-probe support, orphan reap/
identity/corrupt-record/own-record/live-owner paths), `browser/launch.rs` (cache-flag probe
on/off, harvest precedence configured → launch record → snapshot), `browser/cloud.rs` (refresh
release+recreate), `browser/policy.rs` (`url_is_private` literals/suffixes/public hosts),
`browser/mod.rs` loopback (hybrid sidecar routing/reuse/disable/override precedence, closed
cloud session connect retry, vault lease-epoch discarded result), `computer_use/mod.rs`
(downscale via `max_image_dimension`, owner-only persistence, cache pruning), `computer_use/
driver.rs` (overlay auto/explicit policy, `--no-overlay` help probe/args), `computer_use/
daemon.rs` (serve arg flag), `config/browser.rs` (`no_overlay` parsing), and
`cli/tests/doctor_cli.rs` (doctor `--live` DevToolsActivePort harvest).
