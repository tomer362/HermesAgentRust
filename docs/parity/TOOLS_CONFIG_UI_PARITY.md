# `hermes tools` configuration UI, post-setup hooks and toolset scope parity

Upstream sources: `hermes_cli/subcommands/tools.py`, `hermes_cli/tools_config.py`,
`hermes_cli/tools_config_mcp.py`, `hermes_cli/tools_config_providers.py`,
`hermes_cli/tools_config_post_setup.py`, `hermes_cli/tools_config_cua.py`,
`hermes_cli/toolset_scope.py`, `hermes_cli/toolset_validation.py`,
`tools/toolsets.py` and `hermes_cli/web_routers/tools.py` at pinned
`403e21026342e4fb5856fee10926213e10b9e678`.

This branch extends the existing `hermes tools list|enable|disable --platform` surface
without changing its validation, comment-preserving writes or per-runtime defaults.

## Interactive configuration UI (`crates/cli/src/tools_ui.rs`)

- **Entry point**: bare `hermes tools` opens the interactive UI; `hermes tools --summary`
  still prints the non-interactive per-platform summary (`hermes tools --summary <action>`
  keeps its prior action-then-summary behavior).
- **Terminal seam**: `run_with_io(root, input, output, tty)` takes any `BufRead` + `Write`
  pair and an explicit TTY flag. `run` supplies stdin/stdout and `stdin.is_terminal()`;
  prompts flush on both paths (EOF on a TTY prints a newline).
- **Numbered UI**: the main menu lists `Configure CLI`, `Configure API Server`, any
  platform keys already present in `platform_toolsets`, `Configure all platforms (global)`
  (when more than one platform exists), `Reconfigure an existing tool's provider or API key`,
  `Configure shared metrics  (off|collecting locally|sending to Nous)` and `Done`. The checklist lists registry toolsets allowed on the platform as numbered rows
  with `[x]`/`[ ]` marks; numbers (comma/space separated) toggle; `s`/`save` saves and
  returns; `b`/`back` discards; `q`/`quit` exits; EOF backs out cleanly. EOF on the main
  menu exits without writing.
- **Shared metrics row**: reuses the `hermes setup telemetry` consent helpers
  (`crates/cli/src/setup_cmd.rs`): the intro text, default from current collect/send state,
  `telemetry.shared_metrics.enabled`/`send` writes through the comment-preserving writer, and
  collect-only profiles keep their state and are labelled `collecting locally`. EOF at the
  prompt leaves config untouched.
- **MCP server tool checklist**: when `mcp_servers` is configured, the main menu adds
  `Configure MCP server tools` (after the shared-metrics row, preserving prior menu indices on
  profiles without MCP servers). `crates/cli/src/tools_ui.rs` discovers each enabled server's
  tools through an injectable `McpToolProbe` seam (`run_with_io_and_probe`); production
  `LiveMcpToolProbe` runs the existing bounded `hermes_tools::mcp::manage::probe_configured_server`
  on a worker thread with its own current-thread runtime. The numbered per-server checklist
  mirrors upstream `_apply_mcp_checklist`: `*`/`?`/`[` globs are preserved in exclude mode,
  literals track unchecked/checked tools, include mode writes selected names in tool order,
  all-enabled clears both filters, explicit `tools.include: []` reopens with nothing selected,
  re-enabled tools shadowed by a glob print the upstream exclusion warning, and a probe failure
  or skip leaves config untouched. Saves use the comment-preserving editor and failed server
  connections print bounded redacted diagnostics instead of aborting the menu.
- **Saving**: writes `platform_toolsets.<platform>` (and `known_builtin_toolsets.<platform>`)
  through the comment-preserving config editor, drops composite platform aliases and
  restricted toolsets, preserves passthrough/MCP server entries, prints `+`/`-` diffs, and
  prints `No changes ...` instead of writing when the selection is unchanged. Enabling a
  globally suppressed toolset clears matching and fully covered `agent.disabled_toolsets`
  entries in the same write (`#49995`, `#134593`).
- **Provider/API-key configuration**: newly enabled toolsets with a port-supported provider
  category prompt with numbered provider rows (showing `[active]`/`[configured]`), write the
  selected provider's config paths (`web.backend`, `image_gen.provider`, `video_gen.provider`,
  `tts.provider`, `stt.provider`, `browser.engine`), prompt for missing env vars into the
  profile `.env` (Enter skips), and run the provider's post-setup hook when all required keys
  are present. Single-provider categories (Computer Use) skip the picker and run the hook
  directly. The reconfigure menu lists enabled configurable toolsets plus Cancel.
- **Covered categories** (`crates/tools/src/post_setup.rs`): `web`, `image_gen`,
  `video_gen`, `tts`, `stt`, `x_search`, `browser`, `computer_use`, `vision`. Rows match the
  upstream provider names/badges for providers this port implements; no-key rows and rows
  whose auth is owned by a post-setup hook are kept. The speech pickers include Mistral
  (Voxtral TTS), DeepInfra TTS and STT Local command rows for the newly ported speech wire
  subsets/command path.
- **Configured media defaults**: `crates/tools/src/dispatcher.rs` and `crates/cli/src/tools_cmd.rs`
  add `vision`, `image_gen` and `tts` to the CLI default toolset resolution when their config
  sections are present (upstream `hermes-cli` core behavior), while unconfigured profiles keep
  the legacy six-toolset snapshot and explicit `platform_toolsets.cli` lists remain allowlists.
  Media toolset labels in `hermes tools list` describe the extended surfaces.

## Post-setup hooks (`crates/tools/src/post_setup.rs`)

- **Allowlist**: `chromium`, `lightpanda`, `browserbase`, `cua_driver`, `xai_grok`,
  `openai_codex`, `faster_whisper`, `kittentts`, `piper`, `ddgs`. `hermes tools post-setup
  <key>` prints `Running post-setup hook: <key>`, runs the hook, prints
  `Post-setup '<key>' complete`, and exits 0; an unknown key prints the valid list to stderr
  and exits 2 (matching `run_post_setup_command`).
- **Bounded, honest hooks**: this Rust port has no Python/npm package transaction and drives
  a configured CDP browser / injected desktop backend, so hooks check local prerequisites and
  emit actionable hints instead of downloading payloads:
  - `chromium`: checks `browser.executable_path`, `BROWSER_EXECUTABLE_PATH` /
    `AGENT_BROWSER_EXECUTABLE_PATH`, then PATH commands; missing reports the retry command and
    CDP endpoint guidance.
  - `lightpanda`: resolves PATH plus `~/.lightpanda`, `~/.local/bin`, `<profile>/bin`; no
    Windows build (hint mentions WSL2).
  - `browserbase`: verifies a configured CDP endpoint (`BROWSER_CDP_URL` / `browser.cdp_url`).
  - `cua_driver`: resolves `HERMES_CUA_DRIVER_CMD` or `cua-driver` on PATH; missing/invalid
    reports `hermes tools post-setup cua_driver`.
  - `xai_grok`: reads the xAI OAuth store/pool or `XAI_API_KEY` and prints the upstream
    credential messages or `hermes auth add xai-oauth`.
  - `openai_codex`: reads the OpenAI Codex auth store/pool and prints the upstream message or
    `hermes auth add openai-codex` (non-interactive; no device-code prompt).
  - `ddgs`: the DuckDuckGo HTML backend is built in, so it reports ready without a package.
  - `faster_whisper`, `kittentts`, `piper`: report `not available in this port` with the
    supported cloud-provider alternative and perform no download.
- **Install-on-enable**: the dashboard `PUT /api/tools/toolsets/{name}` route now reports
  `post_setup_started` when enabling a toolset has an unsatisfied registered install
  predicate (`cua_driver` is the only upstream `_POST_SETUP_INSTALLED` entry) and runs the
  same bounded hook inline. It also reconciles `agent.disabled_toolsets` and records
  `known_builtin_toolsets`. There is no background action status route yet.

## Platform restrictions and enabled gating

- **Restrictions** (`crates/config/src/toolsets.rs`): `TOOLSET_PLATFORM_RESTRICTIONS` carries
  upstream's `discord` / `discord_admin` -> `discord` scope. `toolset_allowed_for_platform`,
  `filter_allowed_toolsets` and `toolset_platform_restrictions` are shared by config
  validation, the CLI UI/list/enable/disable, RPC, gateway turns/dashboard, room execution
  policy, cron and kanban workers. `platform_toolsets` parses list-literal strings
  (`'["web", "terminal"]'`, `#115866`) and drops restricted names for the queried platform;
  `platform_toolsets_raw` keeps the saved shape for save-time preservation.
- **`agent.disabled_toolsets`** (`crates/tools/src/toolset_scope.rs`): accepts YAML lists and
  JSON/Python list-literal strings. Entries drop directly named toolsets and any toolset whose
  registry tools are fully covered (e.g. `debugging` drops `terminal`, `file`, `web`; `search`
  is a legacy web-search subset). Applied last on CLI chat/default/prompt-size/memory,
  `hermes tools` list/summary/UI, RPC backend + `tools.list`/`toolsets.list`, gateway turns,
  dashboard rows, cron platform/job lists and kanban worker toolsets. `remaining_after_enable`
  clears matching/covered entries when a toolset is enabled.
- **Enabled gating fixes**: RPC `tools.list`/`toolsets.list` no longer treats an explicit empty
  toolset list as "all toolsets enabled"; explicit `[]` is fail-closed (`#82010`). `enable`
  rejects a restricted toolset on another platform with upstream's
  `Toolset '<name>' is not available on platform '<platform>' (only: ...)` message.
- **Non-interactive MCP filters and targets** (`crates/cli/src/tools_cmd.rs`):
  `hermes tools list` prints the upstream `MCP servers:` section for configured servers
  (`[include only: ...]` including an explicit empty include list, `[excluded: ...]`, or
  `all tools enabled`). `hermes tools enable|disable` accepts `server:tool` targets alongside
  toolset names: disable appends the literal tool to `tools.exclude`, enable removes an exact
  literal match (leaving glob patterns untouched), unknown servers fail with
  `MCP server '<name>' not found in config`, and toolset targets keep their existing
  validation, comment-preserving write and no-op messages. Mixed target lists write once.
- **Partial-strip warnings**: `hermes tools list` mirrors
  `tools_config.py::toolsets_partially_stripped` for enabled toolsets whose tools are only
  partially removed by `agent.disabled_toolsets` (e.g. `search` stripping `web_search` from
  `web`), printing the stripped tools/entries and the `hermes tools enable <toolset>` hint.
  Enabling an already-present toolset reconciles matching disabled entries in the same write,
  so the hint is actionable.

## Evidence

- `crates/config/src/toolsets.rs` tests: list-literal parsing, restriction filtering,
  disabled string-list parsing, composite meta names.
- `crates/tools/src/post_setup.rs` tests: allowlist, chromium configured/missing, lightpanda
  PATH lookup/hints, xAI/Codex auth-store and env checks, cua-driver predicate +
  install-on-enable key, honest local-provider gaps, ddgs built-in, catalog rows.
- `crates/tools/src/toolset_scope.rs` tests: direct/composite disabled gating, string list
  forms, enable reconciliation.
- `crates/cli/src/tools_ui.rs` tests (scripted in-memory pseudo-terminal, TTY and non-TTY):
  numbered toggle/save with comment preservation, back/EOF no-op, no-changes save, provider +
  env + post-setup selection, skipped provider still saves toolset, disabled reconciliation,
  global save, reconfigure menu, single-provider hook, shared metrics row toggling consent and
  updating its label, and the MCP server tool checklist through an injected probe (exclude-mode
  glob preservation and literal updates, include-mode write then all-enabled clear, glob-shadow
  warning, skip/failure no-op and redaction).
- `crates/cli/tests/tools_cli.rs`: existing list/enable/disable behavior plus restriction and
  disabled gating, partial-strip warnings + enable reconciliation, MCP server filter display
  and `server:tool` enable/disable/list/no-op/unknown-server validation, bare UI with piped
  stdio and deterministic toggle/back/provider-env/shared-metrics scripts
  (`interactive_stdio_*`), and the interactive MCP menu's bounded connection-failure path.
- `crates/rpc/src/server.rs` unit tests: explicit-empty fail-closed, disabled/restricted gating,
  composite expansion.
- `crates/gateway/src/api_server/mod.rs` test: gateway turn restriction + disabled gating.
- `crates/cli/src/cron_scheduler.rs` test: cron platform/job allowlists respect platform
  scope and `agent.disabled_toolsets`, and default cron toolsets drop suppressed entries.

## Open gaps

- Upstream's separate curses MCP server picker is bounded to a numbered catalog picker
  (`hermes mcp` / `hermes mcp picker` in `crates/cli/src/mcp_picker.rs`: catalog + custom rows,
  install/enable/disable/configure tools/remove/uninstall actions, text table when non-TTY).
  `hermes mcp install` now runs a TTY-only probe + numbered tool checklist (injectable
  `catalog_install_checklist` seam covering prior include, manifest defaults, empty block-all,
  probe failure/no-op and redaction); non-TTY installs keep the no-spawn manifest-filter path.
  `hermes mcp configure` shares the include/exclude/glob selection helper
  (`crates/cli/src/mcp_tool_filters.rs`) with the tools UI. Full curses arrow-key interaction and
  git-bootstrap catalog installs remain open.
- Full upstream `TOOL_CATEGORIES`/plugin provider catalogs, Nous subscription managed rows,
  provider model pickers (image/video/STT/vision model catalogs), voice/model configuration
  panels and plugin-registered provider rows. Media plugin-provider rows are not injected into
  the interactive picker; configured media toolsets default on in CLI resolution but
  provider/model selection still requires config/edit or the existing provider rows.
- Bundle expansion beyond `hermes`, `hermes-cli` and `hermes-<platform>` aliases (composite
  `debugging`/`safe`/`hermes-gateway` definitions), plugin toolsets, `known_plugin_toolsets`
  bookkeeping and the recently-shipped toolset auto-enable rule (`_RECENTLY_SHIPPED_TOOLSETS`
  is empty at the pinned upstream commit).
- Real package/binary download or Python dependency installation in post-setup hooks, local
  faster-whisper/KittenTTS/Piper runtimes, interactive OAuth/device-code sign-in from hooks,
  dashboard background post-setup action spawning/status tailing and
  `POST /api/tools/toolsets/{name}/post-setup`.
- Curses/arrow-key UI parity; this port uses a line-oriented numbered UI as requested for the
  terminal seam.
