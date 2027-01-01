# Auxiliary tools — parity scope and remaining gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`plugins/web/xai/x_search.py`, `tools/desktop_ui.py`, `tools/preview_tool.py`,
`tools/open_preview_tool.py`, `tools/read_preview_tool.py`, `tools/drive_preview_tool.py`,
`tools/annotate_preview_tool.py`, `tools/focus_pane_tool.py`, `tools/tour_tool.py`,
`tools/tour_presets.py`, `tools/set_theme_tool.py`, `tools/tip_tool.py`,
`tools/read_window_tool.py`, `tools/project_tools.py`, `hermes_cli/projects_db.py`,
`tools/connectors/catalog_tool.py`, `tools/connectors/contract.py`,
`tools/connectors/catalog.py`, `tools/connectors/tool.py`, `tools/connectors/targets.py`,
`tools/connectors/managed.py`, `tools/connectors/display.py`, `tools/connectors/mcp.py`,
`tools/connectors/mcp_oauth.py`, `tools/setup_beat_tool.py`,
`session_rules/onboarding_flow.py`, `session_rules/onboarding_first_tasks.py`,
`agent/onboarding_text.py`, `agent/onboarding_record.py`, `tools/toolsets.py` and
`hermes_cli/config_defaults.py`.

This branch adds a bounded set of the remaining auxiliary model-facing tools:
`x_search`, `desktop_preview`, `drive_preview`, `annotate_preview`, `focus_pane`,
`gui_tour`, `read_window_below`, `set_theme`, `show_tip`, `desktop_project`,
`manage_catalog`, `manage_connections` and `setup_beat`.

## Implemented

- **Toolsets and registry wiring** (`crates/tools/src/registry.rs`,
  `crates/tools/src/dispatcher.rs`): new toolsets `x_search`, `desktop_ui`, `project`,
  `catalog`, `connections` and `onboarding`. Every tool is a registry entry with its upstream
  schema, toolset, effect class (`ReadOnly` for `x_search` / `read_window_below`; `External`
  for GUI/card/config/store mutations), `ApprovalPolicy` (`Auto` for reads, `SelfChecked` for
  the desktop/card/config tools whose handlers enforce their own gates) and availability
  checks (`x_search` credentials, `display.in_app_tours` / `display.in_app_tips`,
  `tools.connectors.enabled`). `prepare` classifies read-only calls (`elements`,
  `desktop_preview action=read`, `desktop_project action=list`, `manage_catalog action=search`,
  `manage_connections action=status`, `x_search`, `read_window_below`) as replay-safe and
  writes as external; `approve_external` approves self-checked tools which then fail closed
  in their handlers. New toolsets are opt-in through `platform_toolsets.<platform>` /
  `--toolset`; default platform bundles are unchanged. CLI (`hermes tools`) and dashboard
  toolset labels include the new toolsets.
- **`x_search`** (`crates/tools/src/x_search.rs`): real `POST {base}/responses` xAI Responses
  request (`model`, `input`, `tools: [{"type": "x_search", ...}]`, `store: false`, optional
  `reasoning.effort`), config parsing from `x_search.*` (`model`, `reasoning_effort`,
  `timeout_seconds` floor 30, `retries` floor 0), strict handle normalization (max 10,
  allowed/excluded mutual exclusion), strict `YYYY-MM-DD` date validation (`from <= to`,
  `from` not future UTC), API-key-over-OAuth credential preference (`XAI_API_KEY` first,
  then profile `auth.json` `providers.xai-oauth` / `credential_pool.xai-oauth`), output text
  and inline `url_citation` extraction, `citations` pass-through, `degraded` /
  `degraded_reason` for filtered no-citation answers, structured `HTTPError` / `ReadTimeout`
  / `ConnectionError` envelopes, and retries on 5xx/timeouts/connection errors. The API
  endpoint is injectable via `XSearch::with_endpoint`, raw config `x_search.base_url`, or
  `HERMES_XAI_BASE_URL` / `XAI_BASE_URL`; non-loopback URLs must be HTTPS on `x.ai` so an
  OAuth bearer is never sent off-origin.
- **Desktop/GUI tools** (`crates/tools/src/desktop_ui.rs`): an injectable
  `DesktopBackend` trait (`available`, `request`, `emit`, `preview_act`, `read_preview`,
  `read_terminal`, `close_terminal`, `read_window_below`, `connection_card`, `move_workspace`)
  with a fail-closed default `NoDesktop` (`available() == false`, every operation reports the
  upstream "only available in the Hermes desktop app" copy). Implemented real request
  parsing/payload shaping and response handling for:
  - `read_terminal` (`terminal.read` start/count integer floor validation, visible-screen
    default, empty-answer bridge copy, passthrough JSON) and `close_terminal`
    (`terminal.close` event, blank process_id refusal, upstream ok note without killing the
    process, off-desktop error envelope);
  - a production host bridge (`crates/tools/src/desktop_host.rs`, `DesktopHost` +
    `DesktopHostBackend`) with condvar-synchronized outbound request/event queues, request
    answers/declines/timeouts, deterministic renderer loop tests and `DesktopHost::backend()`
    for `Tools::with_desktop_backend`;
  - `desktop_preview` open/close/read, target normalization (bare domains, localhost,
    backtick stripping, file/path passthrough), existing-directory rejection (plain paths and
    `file://` URIs), integer floor coercion for `start`/`count`, passthrough JSON / text
    wrapping, vault-secret redaction on preview results;
  - `drive_preview` action/target/text/key/scroll-to/integer validation, payload omission of
    unset fields, bridge error/empty-answer/timeout copy;
  - `annotate_preview` add/hold/remove/clear wire verbs (`pin`/`hold`/`unpin`), target
    validation, label forwarding;
  - `focus_pane` pane enum validation and `pane.reveal` emit;
  - `gui_tour` action/surface/side/preset/steps validation, built-in-tour vs preview checks,
    `tour` request payload and timeout copy;
  - `read_window_below` metadata passthrough and unavailable/timeout copy;
  - `set_theme` accent swatch/`theme`/`#rrggbb` and mode validation, layout pass-through,
    picker-alone validation, renderer answer passthrough;
  - `show_tip` text/selector/side validation, trimmed emit payload and success envelope.
- **`desktop_project`** (`crates/tools/src/desktop_project.rs`): real per-profile
  `projects.db` SQLite store (`projects`, `project_folders`, `project_meta`,
  `discovered_repos` with additive optional columns), slugify/collision suffix/slug
  normalization, exact then case-insensitive name/slug/id resolution, idempotent create by
  primary path, profile-global `active_id` pointer, and workspace-move verdict
  (`moved` true / `"pending"` / false with `not_moved_reason` and pending `note`) through the
  desktop backend; session id attached from `Tools::scope_process_registry`.
- **`manage_catalog`** (`crates/tools/src/catalog.rs`): full upstream argument validation
  (top-level/item unknown keys, action/kind/items checks, exact error copy), desktop-card
  gate (`NOT_HERE` off the desktop), search over the profile's existing plugin manifests
  (`plugins::discover_plugins`) and local skills (`skills_list::catalog_for_dashboard`) with
  upstream row shape, platform compatibility check (normalized `darwin`/`win32`/`linux`),
  single bounded approval-card round-trip, skipped/failed/connected/not_connected rows,
  idempotent card-settle behavior for already-failed rows, and enabling an approved plugin in
  `plugins.enabled` (and removing it from `plugins.disabled`) via the comment-preserving
  config editor. Skill rows resolve against installed profile skills.
- **`manage_connections`** (`crates/tools/src/connections.rs`): full upstream
  `MANAGE_CONNECTIONS_SCHEMA` and target/action/account validation copied from
  `tools/connectors/targets.py` (unknown target fields, MCP-vs-hosted routing, alias/to
  rules, `rename`/`display`/`force` checks, exact error copy). Hosted actions route through
  an injectable `HostedConnectors` trait (`status` filtering/hint/unknown slugs, `connect`/
  `reconnect` result rows with `connect_url` in the no-card path, `display` desktop card
  round-trip vs off-desktop status + note, `rename`); default `NoHostedConnectors` fails
  closed with upstream's "Connectors are not available in this session." MCP actions operate
  over the profile's existing `mcp_servers:` config and `mcp-tokens/` store: `enable` sets
  `enabled: true` and drops legacy `disabled`, `authorize` checks cached tokens, and an
  optional desktop card round-trip gates approval.
- **`setup_beat`** (`crates/tools/src/setup_beat.rs`): pure onboarding state machine matching
  upstream beats/order/phases, record shape, shown/answered/wrote/timed-out/recorded/skipped/
  end/done transitions, build-card eligible task catalog and pick validation (ids, labels
  max 32 chars, max 4, fixed `hermes` row), connector look-around offer-once and unlisted
  suggestion refusal, default questions/cards, reminder keys and copy for the main flow, and
  the desktop-only fail-closed gate. Records persist atomically per session under
  `<profile>/onboarding/session-<safe>.json`; `start_onboarding` and `end_onboarding` are
  exposed for the gateway/tests.
- **Shared helpers** (`crates/tools/src/profile_store.rs`): atomic, comment-preserving
  `config.yaml` edits and private JSON state writes.
- **Tests**:
  - `crates/tools/tests/x_search.rs` — loopback fake xAI Responses server (request shape,
    headers, filters, inline citations, degraded flag, 403 structured error, 5xx retries,
    validation without spending calls, OAuth/API-key precedence, missing credentials, bad
    reasoning effort, registry gating and dispatch).
  - `crates/tools/tests/auxiliary_tools.rs` — registry metadata/toolsets/effects/approval,
    explicit toolset selection, config gates, every desktop tool against an injectable fake
    backend and the fail-closed default, project SQLite CRUD/switch/move verdicts, catalog
    search/install/plugin-enable/card timeout, connections validation/hosted routing/display
    card/MCP enable/authorize, and the onboarding flow through card round-trips.
  - Unit tests in each new module for validation and state-machine helpers.

## Parity notes and documented gaps

- **Browser / computer-use slices**: the browser CDP/use/vault and computer-use tools were
  later merged in separate slices (#249/#315) and their gaps are tracked in
  [`BROWSER_COMPUTER_USE_PARITY.md`](BROWSER_COMPUTER_USE_PARITY.md). The desktop/GUI
  affordances here remain independent and depend on an injected `DesktopBackend`.
- **Desktop renderer/IPC not bundled**: the desktop gateway/RPC renderer transport is not
  part of this crate; `DesktopHost` is the in-process host seam and `DesktopBackend` is the
  tool seam. The default `NoDesktop` fails closed, and any real renderer bridge must drive
  `DesktopHost` (or implement card/read answers `preview.act`, `preview.read`, `terminal.read`,
  `tour`, `set_theme`, `window.read`, `connection.card`, `move_workspace`) for a desktop
  client; the RPC server does not yet auto-install a `DesktopHostBackend` for GUI sessions.
- **x_search**: `auth.json` is read from the selected profile directory only (no shared
  global auth-store fallback); OAuth token refresh is not performed (expired token produces
  the upstream structured HTTP error); `User-Agent` uses the Rust crate version; retry
  backoff is capped at 5 s; `x_search.base_url` is a port extension for loopback/proxy tests
  and non-loopback values must remain HTTPS on `x.ai`.
- **desktop_ui**: `react_to_message` remains in the `messaging` toolset; `close_terminal`
  does not yet route through a process-registry `on_close` sink (the `terminal.close` event
  is emitted through the desktop backend), and process live-output streaming
  (`agent.terminal.output`) is not wired; localizable onboarding
  questions are English only; preview vault redaction is generic sensitive-text redaction
  rather than the upstream registered-vault-value registry; `gui_tour`/`show_tip` read
  `display.in_app_tours` / `display.in_app_tips` from raw config (defaults true); preview
  result rendering is pass-through JSON; desktop renderer-side validation (layout presets,
  swatch revalidation, etc.) is delegated to the backend.
- **desktop_project**: no live per-session `cwd_source` / gateway policy tracking, so `list`
  reports the profile-global `active_id` and a switch only moves a live session when the
  backend implements `move_workspace` and the tool has a session id; archived-project
  listing, folder add/remove, archive/restore, discovery policy and repo scan cache APIs are
  not exposed as tools (they are not part of `desktop_project`'s upstream schema either).
- **manage_catalog**: the plugin catalog and Skills Hub now exist in the CLI/tools crates
  (`docs/parity/PLUGINS_CLI_PARITY.md`, `SKILLS_REMOTE_PROJECT_PARITY.md`) but this tool
  still reads existing local plugin manifests/profile skills and resolves only locally
  installed plugins/skills. Cloning/installing through the remote catalog or hub, ClawHub
  identifier aliases, SHA/pin handling, the kill list, runtime activation of newly installed
  MCP servers and the async live-operation / RPC `connection.respond` retry loop are not
  wired into the tool. The card is one bounded synchronous round-trip; approved local
  plugins are enabled in `plugins.enabled` and previously installed skills report
  "already installed".
- **manage_connections**: the hosted Nous Tool Gateway / portal client and account APIs are
  not ported; `HostedConnectors` is the injectable seam and its default fails closed with
  "Connectors are not available in this session." Hosted desktop card blocking/watchers,
  account label/alias resolution through the portal, `reconnect` repair polling and URL
  hiding in desktop card results are not ported. MCP `install`/`enable`/`authorize` now route
  through `McpConnectorRuntime`/`RealMcpConnector` (`crates/tools/src/mcp/connector.rs`):
  catalog installs (validated `HERMES_OPTIONAL_MCPS`/checkout manifests, or an injected catalog
  root) enforce declared env specs and the `.env`-only secret boundary, forward card
  `targets[].env`, preserve prior tools filters and probe before saving; OAuth entries start a
  background PKCE flow with a deferred commit handler; `authorize` reuses cached tokens with a
  discovery probe or returns an `initiated` row with `connect_url` (no-card note); `enable`
  probes tools and invalidates the session connection so the next turn reconnects. Remaining
  MCP gaps: git-bootstrap catalog installs, device-flow selection in card authorize, the full
  blocking async card watcher/`connection.respond` retry loop (the card stays one bounded
  round-trip), and the desktop card for hosted MCP actions still collapses to a single
  approval round-trip.
- **setup_beat**: the run record is stored per session in `<profile>/onboarding/` rather
  than `session_metadata.model_config` (no tool-facing `model_config` writer exists in the
  Rust session store yet); session id defaults to `HERMES_SESSION_ID`/`HERMES_UI_SESSION_ID`
  or `default` unless set through `Tools::scope_process_registry`; the upstream
  `observe_tool_result` hook that lets `set_theme` / `manage_connections(display)` /
  `gui_tour` results auto-settle onboarding beats is not wired; localized question copy,
  `apply` sessionless/retired install-flag writes, the full first-task prompt/skill guidance
  body and late-adoption/install-flag config updates are not ported.
- **Defaults and platform folding**: the new toolsets are explicit opt-ins, so existing default
  platform toolset lists (`cli_default_toolsets`, gateway API server defaults) are unchanged.
  Upstream's automatic `x_search` injection into default bundles when xAI credentials exist and
  core `manage_connections` inclusion when connectors are available are not folded into defaults.
  Upstream's desktop-session folding of `desktop_ui`/`project`/`catalog`, onboarding-chat-only
  folding of `onboarding`, and `session_platform_tool_drops` for non-desktop sessions are not
  ported: the toolsets can be selected explicitly on any surface and each handler enforces its
  own desktop/onboarding gate (e.g. `manage_catalog` returns `NOT_HERE` off the desktop;
  `setup_beat` refuses when no run record exists for the session).
