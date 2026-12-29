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

## Remaining gaps

- **Browser launcher/backends**: launcher seams exist, but `browser_exec` does not yet
  auto-launch Chromium/Lightpanda from the session layer, auto-install PM Chromium, harvest
  `DevToolsActivePort` from a real browser during doctor `--live`, copy/consent the real profile,
  run cross-process launcher holder leases/reaping, or wire cloud provider sessions into
  `browser_exec` lifecycle (the cloud seam is API/session create+release only; managed Nous
  gateway auth/idempotency keys and hybrid local sidecar routing are not ported). `/browser
  connect` validates/probes an existing endpoint but does not launch a local debug browser when
  the default port is unreachable. Proxy support is HTTP CONNECT only (no TLS-to-proxy, system
  proxy discovery or client certs); Lightpanda's `--http-cache-dir` support probe and orphan
  reaper are not ported. Browser Use Python harness/daemon and `BU_*` env contract are absent.
- **`browser_exec`**: still a bounded line-oriented subset (no embedded Python/daemon): target
  persistence is a workspace manifest (targets are shared across processes by session name,
  which is weaker than daemon-private sessions); imports are allowlisted no-ops and expressions
  cover only simple literals/variables/basic operators; screenshots use the pure-Rust PNG/BMP
  codec (other raster formats pass through unresized) and attach as JSON data URLs rather than
  native multimodal content blocks.
- **`browser_cdp`**: no OOPIF live supervisor routing for `frame_id` (treated as a target
  attachment), no cloud signed-URL refresh, no CDP event streaming beyond the dialog
  supervisor. Private-page targeting guards for browser-level/worker calls do not yet probe
  the current target list fail-closed; literal URL/param/expression guards cover the
  documented methods.
- **`browser_dialog`**: supervisor attaches lazily and best-effort (standard page targets
  only, no OOPIF dialog bridge magic-host XHR interception); already-open dialogs before
  supervisor attach are not replayed. Auto-policy dialogs are answered but not archived in
  the recent-dialogs ring buffer.
- **`browser_vault`**: JSON file at rest is mode 0600 but not encrypted with Fernet/keychain;
  external managers (1Password/Bitwarden), `save_login` masked prompts, TOTP minting,
  payment/address field fills, trusted typing/read-back verification, focus-page tab
  selection, preview/plugin page backends, human-lease fencing and saved-login CLI commands
  are not ported.
- **`computer_use`**: cua-driver stdio MCP transport and backend mapping exist, but `install`,
  `doctor` (health_report MCP matrix), macOS `permissions grant` via LaunchServices, private
  embedded daemon modes/signing validation, capability element tokens/stale-element handling,
  AX tree Markdown fallback, screenshot dedup/persistence/downscaling, cursor overlay tuning,
  Bot Desktop lease/autostart, plugin backend registry and platform display checks remain
  unported. The default backend still fails closed; hosts/tests inject `CuaDriverMcpBackend` or
  a fake backend.
- **Config/CLI surfaces**: `hermes tools` now has a numbered interactive picker for the
  port-supported providers (see `docs/parity/TOOLS_CONFIG_UI_PARITY.md`); `browser.connect`
  CLI/slash/dashboard commands and `computer-use status` exist, while browser package
  downloads, `computer-use install/doctor/permissions grant`, static browser/computer-use
  config validation beyond the schema, and saved-login CLI flows remain upstream-only.
