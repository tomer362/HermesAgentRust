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

## Remaining gaps

- **Browser launcher/backends**: launcher seams plus holder leases/handover exist, but
  `browser_exec` does not yet auto-launch Chromium/Lightpanda from the session layer, auto-install
  PM Chromium, harvest `DevToolsActivePort` from a real browser during doctor `--live` (the
  parser/probe helper is used by launches), copy/consent the real profile into the live browser
  session layer, or wire cloud provider `CloudSessionLifecycle` sessions into `browser_exec`
  endpoint precedence (managed Nous gateway auth/idempotency keys and hybrid local sidecar
  routing remain unported). `/browser connect` validates/probes an existing endpoint but does
  not launch a local debug browser when the default port is unreachable. Proxy support is HTTP
  CONNECT only (no TLS-to-proxy, system proxy discovery or client certs); Lightpanda's
  `--http-cache-dir` support probe and orphan reaper are not ported. Browser Use Python
  harness/daemon and `BU_*` env contract are absent.
- **Real profile**: snapshot/classification/Local-State/login-metadata seams are implemented and
  tested, but `browser.use_real_profile` does not yet auto-launch the user's real browser binary
  on the copy, `hermes browser close-profile`/`export-signins` remain explicit parity errors, and
  cookie-survival/autofill password resolution over the real-profile CDP browser is not wired.
  The snapshot copies SQLite auth DBs as private files rather than SQLite online-backup, so a
  live-browser write lock is surfaced by the injectable lock probe instead of per-file backup
  deadlines.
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
