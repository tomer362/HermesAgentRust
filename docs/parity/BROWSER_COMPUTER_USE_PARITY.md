# Browser CDP and computer-use tools — parity scope and remaining gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/browser_cdp_tool.py`, `tools/browser_use_cli.py`, `tools/browser_dialog_tool.py`,
`tools/browser_vault_tool.py`, `tools/browser_url_policy.py`, `tools/computer_use_tool.py`,
`tools/computer_use/*`, `browser/*`, `agent/vault_store.py`, `utils/url_safety.py` and the
`browser`, `browser-cdp`, `browser-use`, `computer_use` toolsets.

This branch adds a bounded model-facing browser/desktop slice backed by a real plaintext
`ws://` CDP WebSocket client and an injectable computer-use backend, with loopback fake-CDP
tests.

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

## Remaining gaps

- **Browser launcher/backends**: no packaged Chromium launcher, Lightpanda engine, real-profile
  copy/consent flow, cloud providers (Browserbase/Browser Use/Firecrawl/Nous gateway),
  local hybrid sidecar routing, `BU_*` environment contract, process-group daemon ownership,
  `/browser connect` live override registry, or Browser Use Python harness execution. Only an
  operator-configured CDP endpoint is driven. Discovery is limited to `/json/version` and
  plaintext `ws://` (no `wss://` TLS or proxy bypass).
- **`browser_exec`**: upstream's full Python harness and its helper library are not embedded;
  this port provides a bounded line-oriented helper subset. HTTP-context/session persistence
  is per-process in-memory (not daemon-backed), there is no native multimodal screenshot
  attachment/resizing, and arbitrary Python top-level expressions/imports are unsupported.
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
- **`computer_use`**: no `cua-driver` MCP binary transport/daemon, macOS TCC permission
  doctor/grant, AX tree capture/downscaling/image persistence, screenshot dedup across
  sessions, Bot Desktop lease/autostart integration, plugin backend registry, or platform
  display checks. The default backend fails closed; tests/hosts inject a backend.
- **Config/CLI surfaces**: `hermes tools` now has a numbered interactive picker for the
  port-supported providers (see `docs/parity/TOOLS_CONFIG_UI_PARITY.md`); `hermes computer-use`
  and `hermes browser connect` subcommands, browser package downloads, `browser.*`
  migration/doctor live probe and config setter validation beyond the existing schema remain
  upstream-only.
