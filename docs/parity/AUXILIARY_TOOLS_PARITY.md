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

## Depth slice 2 additions

- **Hosted connector client** (`crates/tools/src/hosted_connectors.rs`): concrete
  `PortalHostedConnectors` over an injectable `PortalTransport` (bounded blocking reqwest default),
  injectable endpoints and token provider. Implements paginated `GET /v1/connectors`, the
  `POST /v1/connectors/connections` mint body (`alias`, `connectionId`, `reinitiate`,
  `initiator=agent_tool`, never retried), reconnect repair without a mint for already-active
  targets, `force` re-mint by the named account id, per-account status reads, portal account
  listing (`GET /api/v1/connectors/accounts`) with alias-or-label matching and `PATCH` renames
  with upstream tool-error copy, and failed-mint enrichment (misrouted local MCP names and guessed
  slugs naming the closest listed connector). Profile auth resolves
  `TOOL_GATEWAY_USER_TOKEN` from the profile environment, then the profile/root `auth.json`
  `providers.nous` bearer (including the guest connectors token with `nous.guest` on).
  `ConnectionsTool` merges portal accounts into `status` (alias, label, status, active, retired)
  and converges on the portal account failure paths.
- **Desktop connector card and watcher** (`crates/tools/src/connections.rs`):
  `connect`/`reconnect` on a desktop backend open a card payload carrying per-target state,
  `connect_url` and `connection_id`, poll each minted account's status route through an injectable
  `ConnectionWatch` (attempt budget + sleeper), apply active/failed/revoked/inactive/expired
  outcomes, settle unsettled targets as `not_connected` with `timed_out`/`settled_by: deadline`,
  and strip links and account ids from the model result. Off-desktop results keep `connect_url`.
  A card answer may carry per-target `state`/`status` overrides (skip/not_connected/failed/expired).
- **Onboarding `observe_tool_result`** (`crates/tools/src/setup_beat.rs`): `Applied` events settle
  `theme`/`layout` from `set_theme`, `connectors` from `manage_connections(action="display")` and
  `tour` from `gui_tour(action="start")`, including `already_theme`/`already_layout` reminders and
  waiting-card clearing. The dispatcher invokes the hook after any tool result in a session that
  carries the `onboarding` toolset and has a session id. `setup_beat` also writes the install flag
  on run end (`onboarding.run: false` + `onboarding.seen.profile_build_offered: true`, preserving
  config comments, skipped while another run is active, never for sessionless runs), marks
  `onboarding.run: true` on `start_onboarding`, and exposes `retire_conversational_runs` (used by
  the sessionless `onboarding.state` RPC).
- **Onboarding copy** (`crates/tools/src/setup_beat.rs`, `crates/tools/src/onboarding_guidance.rs`):
  the name-card question is localized from the run locale (ar/de/es/fr/ja/ru/zh/zh-hant) matching
  upstream `onboarding_text.question`; the full first-task catalog, task gates, skill resolution
  list and `build_guidance` prompt body (how-to-work, preview pane line, connector page guidance,
  page library pins, OS/host/remote lines, close wording) are rendered for `build_*` reminders.
- **Defaults and session folding** (`crates/config/src/toolsets.rs`,
  `crates/tools/src/toolset_scope.rs`, `crates/tools/src/dispatcher.rs`,
  `crates/gateway/src/api_server/mod.rs`, `crates/rpc/src/{backend,server,session_ops,tools_ops}.rs`):
  `platform_default_toolsets_for_profile` (and the CLI/gateway/rpc callers) injects `x_search`
  when xAI credentials resolve and `connections` when connectors are enabled with a Nous bearer,
  only for implicit bundles; `session_platform_tool_drops` and `session_disabled_toolsets` expose
  the desktop-only `catalog`/`onboarding` gating; `fold_gui_surface_toolsets` and
  `onboarding_chat_toolsets` fold `desktop_ui`/`project`/`catalog` into desktop GUI sessions,
  `project` into TUI sessions, and `onboarding` into chats with a run record (explicit empty lists
  stay empty, `desktop_ui` survives disabled_toolsets). `apply_session_toolset_folds` runs in the
  RPC backend, `tools.show`, `tools.list`/session inventory and the gateway tool resolver.
- **Tests**: `crates/tools/tests/auxiliary_tools_depth2.rs` (portal pagination/auth/header,
  status accounts, rename alias/label/errors, reconnect repair/force/label, unknown slug detail,
  desktop watcher link hiding/outcomes/deadline, profile auth fallback, observe hook + dispatcher
  integration, localized question + guidance body, install-flag/sessionless retirement, credential
  defaults, session folding).

## Depth slice 3 additions

- **Guest identity minting and portal entitlement** (`crates/tools/src/guest_identity.rs`,
  `crates/tools/src/hosted_connectors.rs`): injectable `ensure_guest_identity_with` /
  `ensure_guest_identity` mirror upstream `anon_auth.ensure_portal_identity`'s bounded connector
  flow — `POST /api/anonymous/create` (`preview_full_connectors` env body, anonymous secret header,
  `anon_` token check), optional `HERMES_ANON_API_SECRET`, `POST /api/anonymous/token` with the
  client block and `purpose=connectors`, connectors-only scope detection storing
  `connectors_token` vs an inference `access_token`, welcome/inference URL validation, atomic
  `auth.json` state persistence, upstream failure-code table/copy, retry ladder and per-profile
  mint memo with cooldowns (terminal codes stop retries; `nous.guest: false` never mints), and
  resuming the token exchange from a stored `anon_token`. `portal_connectors` exposes
  `managed_tools_claimed` (valid unexpired JWT, literal `true` only) and
  `managed_tools_rolled_out_with` (account API `GET /api/oauth/account` probe for opaque/expired
  tokens). `connections_available_with` enables connectors for explicit
  `TOOL_GATEWAY_USER_TOKEN`, stored guest identities, explicit `nous.guest: true` profiles
  awaiting their first mint, and account tokens whose `managed_tools` claim/probe says yes.
  `PortalHostedConnectors::ensure_identity` mints on the first hosted `connect`/`reconnect`/
  `rename` action (desktop `ConnectionsTool` and RPC registry).
- **Portal connector client** (`crates/tools/src/portal_connectors.rs`): concrete
  `PortalConnectorClient` over `PortalTransport` with injectable origin/token provider:
  authenticated member + unauthenticated public catalog, account list/rename/delete validation,
  tool listings (`If-None-Match`/304, ETag header, unknown facet -> `unclassified`, lowercased
  categories, `no_auth` alias), policy get/set validation and member policy composition
  (`compose_connector_write`/`compose_tools_write` for unrestricted/deny-all/allow/deny layers),
  and the member-scoped tool cache (`read_tools`, 24 h TTL, `<home>/cache/connectors/<origin>/<member>/<slug>.json`,
  ETag revalidation, stale fallback on errors, cache unlink on `connector_not_found`, opaque
  tokens bypassing the cache). Errors carry kind (`Auth`/`NotFound`/`Conflict`/`RateLimited`/
  `Unavailable`/`InvalidResponse`/`InvalidSlug`), code, status and request id.
- **Concrete RPC connector registry** (`crates/rpc/src/connectors_portal.rs`,
  `crates/rpc/src/server.rs`): `PortalConnectorRegistry` is the default RPC `ConnectorRegistry`
  and remains fail-closed on a bare profile. It wires `connectors.list` (contract rows),
  `connectors.connect` (gateway mints, `connection_id`/alias repair lookup, operation snapshot),
  `connectors.catalog` (member vs public), `connectors.accounts`/`.rename`/`.remove` (guest mint
  on creating actions, upstream refusal codes for alias conflicts/not found/invalid/org
  required/auth), `connectors.tools` (cached listing), `connectors.policy.get`/`.set` (contract
  transform and member composition with `expectedRevision`), plus a bounded in-memory operation
  store: `operation.status` (deadline auto-settle), `operation.wake` (account status poll and
  settle), `connection.respond` (skip answers and `continue`/`deadline`/`interrupt` settlement).
  `with_transport` / `with_clock` seams keep tests deterministic; `UnavailableConnectorRegistry`
  stays available as an explicitly injected fail-closed registry.
- **Onboarding persistence** (`crates/tools/src/profile_store.rs`,
  `crates/sqlite/src/session_resources.rs`, `crates/tools/src/setup_beat.rs`,
  `crates/rpc/src/onboarding.rs`): tool-facing session metadata helpers
  (`session_metadata_exists`, `read_session_model_config_value`,
  `write_session_model_config_value`, `session_ids_with_model_config_key`, and SQLite
  `session_ids_with_model_config_key`) store the run record as
  `session_metadata.model_config.onboarding_run` whenever the session row exists, preserving
  sibling keys; the legacy `<profile>/onboarding/session-*.json` file remains the fallback for
  standalone sessions. `records()`/`active_record()` merge both stores newest-first, and
  retirement updates both stores. RPC `onboarding.state`/skip/start reuse the shared record
  helpers; `onboarding.start` now returns `opening_prompt` for a newly created chat.
- **Onboarding guidance, copy and skills** (`crates/tools/src/onboarding_guidance.rs`,
  `crates/tools/src/setup_beat.rs`, `crates/tools/src/dispatcher.rs`): `SkillIndex` resolves
  profile-local enabled skills (name/path/declared-name aliases) and plugin-attached skills
  (`namespace:skill` / exact qualified name), dropping missing skills from `build_guidance` (the
  profile-los-empty identity fallback keeps the port's no-bundled-skills behavior); `Tools`
  propagates plugin skills into `SetupBeatTool`. Added localized greetings for all upstream
  desktop languages, `facts_block`, the full hidden `opening_prompt`, typed-answer hints in
  `wrote` reminders and `turn_note`, and `onboarding_prelude` (greeting/name-card scripted step
  without repeating a greeting already in history).
- **One-shot footprint and recently-shipped seam** (`crates/tools/src/toolset_scope.rs`,
  `crates/tools/src/delegate_task.rs`, `crates/tools/src/dispatcher.rs`,
  `crates/cli/src/main.rs`): `session_disabled_toolsets(..., oneshot=true)` adds
  `ONESHOT_DISABLED_TOOLSETS` (`clarify`), `is_single_query_session` reads the env marker,
  `Tools::with_oneshot_footprint` (wired for CLI one-shot/query runs) drops `clarify` and serves
  `oneshot_tool_schemas` (`delegate_task` loses live-control/background params and `group`,
  joined description). `known_builtin_toolsets` parsing and
  `enable_recently_shipped_toolsets` implement the decline-list/composite-subset rule with the
  pinned upstream empty `RECENTLY_SHIPPED_TOOLSETS` set.
- **Tests**: `crates/tools/tests/auxiliary_tools_depth3.rs` (model_config persistence/merge/retire,
  skill filtering/plugin mapping/end-to-end reminder, greeting/opening prompt/prelude/turn note,
  typed theme hint, entitlement guest/claim/probe + concrete guest mint, one-shot drops/schema);
  `crates/rpc/tests/connectors_portal_registry.rs` (end-to-end RPC registry list/connect/status/
  wake/respond/catalog/accounts/rename/remove/tools cache/policy get+set, guest mint, fail-closed
  default); unit tests in `guest_identity.rs`, `portal_connectors.rs` and `toolset_scope.rs`.

## Depth slice 4 additions

- **Onboarding record compression tips and delete hooks** (`crates/tools/src/profile_store.rs`,
  `crates/tools/src/setup_beat.rs`, `crates/rpc/src/server.rs`): `resolve_session_tip` resolves a
  session id through `hermes_sqlite::compression_tip`; `load_record` reads the live tip when a
  conversation rotated, `save_record` writes at the tip, and `records`/`run_tips`/`open_session_ids`
  deduplicate compression copies. `delete_chat` mirrors upstream's session delete hook: deleting the
  compression tip holding an active run ends it (`ended_by: "deleted"`) on every older SQLite copy and
  legacy file, closes the install flag before the delete when it is the last open run, and restores
  the flag when the delete is refused or fails. RPC `session.delete` routes through this hook.
- **Onboarding turn injection and hidden opening turn** (`crates/runtime/src/lib.rs`,
  `crates/rpc/src/backend.rs`, `crates/rpc/src/server.rs`): the native turn loop has a deterministic
  scripted prelude (`prelude_call_id`, `PreludeStep`, `TurnInjection`) that plays the setup_beat
  greeting/name-card tool call before the first model call and appends an ephemeral turn note to the
  API user row (never persisted); the RPC `ProfileBackend` computes both from the session's active
  record and scopes the process/tool registry to the request session id so `setup_beat` targets the
  right chat. `onboarding.start` now admits the opening prompt through `prompt.submit` as a hidden turn
  with deterministic `submission_id: onboarding-opening:<run_id>` while still returning
  `opening_prompt`; the RPC server suppresses the turn note while a `setup_beat` card is open.
- **Guest identity shared store and dead guests** (`crates/tools/src/guest_identity.rs`): injectable
  shared-store helpers use `HERMES_SHARED_AUTH_DIR` or `<root>/shared/nous_auth.json`; guest creation
  adopts a differing shared identity (never replacing a profile's signed-in account with a shared
  guest), seeds an empty shared store from the profile, persists minted/exchanged guests to it, and
  retires dead guests (`clear_dead_guest`) on an `anon_credential_dead` exchange before minting a
  replacement once (respecting token/account matching and mint-memo reset).
- **Tool-search surface gating and saved composites** (`crates/tools/src/deferral.rs`,
  `crates/tools/src/toolset_scope.rs`, `crates/tools/src/dispatcher.rs`,
  `crates/gateway/src/api_server/mod.rs`, `crates/rpc/src/backend.rs`): deferred classification now
  matches upstream (explicit list wins, core stays eager, every other non-direct-GUI toolset defers),
  `tool_call`/`tool_describe` report desktop-GUI surface, unavailable-context and session-scope
  reasons instead of a generic direct-tool hint, `expand_saved_composite_toolsets` reverse-maps saved
  legacy names/composites (`debugging`, `safe`, `web_tools`) by tool membership, platform bundle
  aliases (`hermes-<platform>`) resolve as defaults, and RPC `ProfileBackend` applies the one-shot
  footprint (clarify drop + joined `delegate_task` schema) for `source: "oneshot"` sessions.
- **Tests**: `crates/tools/tests/auxiliary_tools_depth4.rs`, `crates/runtime/tests/onboarding_prelude.rs`,
  `crates/rpc/tests/onboarding_depth4.rs`, and unit tests in `crates/rpc/src/backend.rs`.

## Depth slice 5 additions

- **Guest browser challenges and shared-store lock** (`crates/tools/src/guest_challenge.rs`,
  `crates/tools/src/guest_identity.rs`): `browser-v1` challenges on `428 challenge_required`
  are parsed with upstream same-origin/printable/clamp rules, per-profile pending state and
  attempt/outcome/cooldown tracking (`pending_challenge`, `record_host_outcome`, host hints),
  and an injectable `ChallengePresenter`/clock/sleeper runtime (`ChallengeOptions`).
  `ensure_guest_identity_with_options` presents required challenges (desktop announces optional
  ones), polls `/api/anonymous/challenge/status` (`pending`/`needs_interaction` wait, 4xx except
  429 ends the poll, transport/5xx stays pending), re-mints once, records the pending challenge
  and fail-fast cooldown on a second 428, and still refuses `pow_` with the upstream
  proof-of-work copy (the portal page owns the browser proof of work). Background callers and
  gateways publish the challenge without waiting; `ensure_guest_identity_with` keeps the
  synchronous no-wait contract and production `ensure_guest_identity` uses the interactive
  preset. Shared `nous_auth.json` read-modify-write, adoption seeding and dead-guest removal now
  hold the cross-process `<shared>/nous_auth.lock` via `hermes_config::file_lock::FileLock`.
- **Hosted connector search/describe/execute routes and tool-search bridge**
  (`crates/tools/src/connector_search.rs`, `crates/tools/src/hosted_connectors.rs`,
  `crates/tools/src/deferral.rs`, `crates/tools/src/dispatcher.rs`,
  `crates/tools/src/connections.rs`): `PortalHostedConnectors` implements
  `POST v1/connectors/search` (`useCase` queries), `POST v1/connectors/schemas` (both vendor
  slug candidates, file-input schemas converted to path strings with the upstream note) and
  `POST v1/connectors/execute` (single-call body with an `Idempotency-Key`, one 502/503/504
  retry, `TOOL_NOT_FOUND` literal-slug fallback, structured connection-required/error fields,
  `dataUse` -> `data_use`, account passthrough and position-preserving batch assembly). The
  hosted connector trait exposes injectable search/describe/execute seams with fail-closed
  defaults. `ToolCatalog` merges connector search hits (`source: connectors`,
  `source_name: <connector>`) with local search, describes composed `connectors__<slug>__<TOOL>`
  names, attaches structured `connectors` failure hints, resolves connector-only `tool_call`
  entries to `connectors__execute` batches, and dispatcher `prepare`/`approve_external`/`invoke`
  route both the batch sentinel and direct connector calls when `manage_connections` is in the
  session toolset. Mixed local/connector batches, malformed names and out-of-scope sessions fail
  with upstream copy. Remaining connector tool gaps: the legacy array execute form is not sent
  when a gateway rejects the single-call body, connector file staging/download saving is not
  ported, 429 `Retry-After` execute retries are not performed, and local tools mixed into one
  `tool_call` batch still require separate calls.
- **Dashboard session deletion hooks** (`crates/tools/src/setup_beat.rs`,
  `crates/gateway/src/api_server/dashboard/session_depth.rs`,
  `crates/gateway/src/api_server/sessions.rs`, `crates/rpc/src/server.rs`):
  `setup_beat::delete_chats_guarded` wraps multi/single dashboard deletions (install flag closes
  before deleting the last open run and restores on refusal or partial delete; deleted live tips
  end `deleted` on remaining compression copies) and `compat_session_delete`,
  `compat_bulk_delete`, `compat_empty_delete` and the gateway `DELETE /api/sessions/{id}` route
  use it (empty sweeps retire legacy records via `end_deleted_sessions`). Gateway delete routes
  also fire the `on_session_delete` plugin hook through
  `RpcServer::notify_session_deleted` with upstream's primary/deleted_ids/profile payload.
- **Onboarding skill resolution** (`crates/tools/src/onboarding_guidance.rs`): `SkillIndex` now
  merges a configured or injected bundled skill tree (`HERMES_BUNDLED_SKILLS`/checkout `skills/`
  via `for_profile`, deterministic `for_profile_with_bundled` seam; disabled skills stay
  excluded) with profile-local skills, and maps catalog plugin ids (`<catalog-name>:<skill>`) to
  the installed plugin's registered qualified name through the installer-owned
  `plugins/.install-metadata.json` record (ambiguous install claims resolve to `None`).
- **Gateway API-server one-shot policy** (`crates/gateway/src/api_server/mod.rs`):
  `TurnSurfaces` carries `oneshot`; preparation detects a stored session whose `source` is
  `oneshot`, and tool resolution then drops the `ONESHOT_DISABLED_TOOLSETS` (`clarify`, even
  when a prompt surface is attached) and applies `Tools::with_oneshot_footprint` (joined
  `delegate_task` schema without live-control parameters).
- **Tests**: `crates/tools/tests/auxiliary_tools_depth5.rs` (challenge success/timeout/host
  hint/no-wait/off-origin/pow, shared-store lock file, bundled skill fallback + catalog plugin
  mapping, batch delete guard, catalog connector search/describe/batch sentinel, end-to-end
  tools dispatch for search/describe/tool_call/direct connector calls, wire contract for
  search/schemas/execute/fallback/errors), dashboard
  `crates/gateway/src/api_server/dashboard/session_onboarding_tests.rs` (single/bulk/empty
  delete hooks + refused delete flag restore), gateway mod tests for the one-shot tool surface
  and stored-source detection, plus unit tests in `guest_challenge.rs` and
  `connector_search.rs`.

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
- **manage_connections**: `PortalHostedConnectors` is the concrete injectable gateway/portal
  client; the default `NoHostedConnectors` still fails closed with "Connectors are not available in
  this session." Guest identity minting, portal `managed_tools` entitlement probing, portal
  policy/catalog/tools/accounts routes and the concrete RPC connector registry are ported (slice
  3). Remaining connector gaps: guest-pending availability is counted only for profiles with an
  explicit `nous.guest: true` config (a bare unconfigured profile stays fail-closed so default
  toolset resolution is unchanged), browser challenge polling and proof-of-work are not ported
  (challenge answers return the upstream refusal); slice 4 adds shared-store adoption and
  dead-guest retirement/replacement over `<root>/shared/nous_auth.json` (best-effort atomic writes
  without a cross-process lock file); there is no
  background operation watch thread or `connection.update` streaming broadcast (operations refresh
  on `operation.wake`/deadline/CLI tool watcher), and the RPC operation store is in-memory and
  covers hosted connector targets only; the desktop connector card uses a single blocking
  `connection_card` round-trip followed by the bounded injectable watcher (no concurrent watcher
  during the card wait). MCP `install`/`enable`/`authorize` now route through
  `McpConnectorRuntime`/`RealMcpConnector` (`crates/tools/src/mcp/connector.rs`): local catalog
  installs (`HERMES_OPTIONAL_MCPS`/checkout manifests or an injected catalog root) enforce declared
  env specs and the `.env`-only secret boundary, forward card `targets[].env`, preserve prior
  tools filters and probe before saving; OAuth entries start a background PKCE flow (or RFC 8628
  device authorization when `oauth.flow: device`) with a deferred commit handler; `authorize`
  reuses cached tokens with a discovery probe or returns an `initiated` row with `connect_url`
  (no-card note), selecting RFC 8628 device authorization when `oauth.flow: device`; `enable`
  probes tools and invalidates the session connection so the next turn reconnects. Catalog
  entries with a git install block are bootstrapped through the injectable `CatalogInstallSeam`
  (`<profile>/mcp-installs/<name>`, shallow branch/tag clone, SHA full-clone checkout, bootstrap
  steps, `${INSTALL_DIR}` expanded into the saved command/args). Remaining MCP gaps: the full
  async live-operation / `connection.respond` retry loop and streaming card watcher (the card
  stays one bounded round-trip), and the desktop card for MCP actions is a single bounded
  approval round-trip.
- **setup_beat / onboarding**: run records persist in
  `session_metadata.model_config.onboarding_run` when the session row exists (legacy
  `<profile>/onboarding/session-*.json` fallback otherwise); reads/writes resolve the live
  compression tip, `delete_chat` ends records on session deletion (wired for RPC `session.delete`;
  gateway dashboard/bulk delete routes are not yet wrapped), and RPC `ProfileBackend` scopes
  `Tools::scope_process_registry` to the request session id. The `observe_tool_result` hook is
  wired through the dispatcher for sessions that carry the `onboarding` toolset (no
  `valid_tool_names` agent object is consulted). First-task guidance filters/resolves profile and
  plugin-attached skills, but this port does not ship upstream's bundled skill tree, so a profile
  with no skills at all keeps the identity fallback; plugin skills map by namespace/qualified name
  rather than catalog plugin id to manifest-name indirection. `onboarding.start` submits the
  `opening_prompt` as a hidden turn through `prompt.submit` with a deterministic submission id and
  the RPC turn loop injects the greeting/name-card prelude and turn note (`TurnInjection`); the
  persisted opening user row does not yet carry a `display_kind` marker because `Message` has no
  display metadata field, so history projection shows it as an ordinary user row. Localized
  question copy matches the upstream name-only localization (other beats English).
- **Defaults and platform folding**: automatic `x_search` injection and `connections` inclusion
  are gated on resolvable credentials/bearer and implicit bundles; explicit
  `nous.guest: true` guest-pending counts as connectors-available, while a bare unconfigured
  profile remains fail-closed. `known_builtin_toolsets` parsing and the recently-shipped
  decline/composite-subset seam are implemented with the pinned upstream empty recently-shipped
  set; saved legacy composites (`debugging`, `safe`, `web_tools`) expand by tool membership and
  `hermes-<platform>` bundle aliases count as defaults in the dispatcher and gateway resolvers.
  Session folding is applied in the RPC backend, `tools.show`/inventory and gateway resolver; the
  classic CLI one-shot path and RPC `ProfileBackend` sessions with `source: "oneshot"` apply the
  oneshot footprint (clarify drop + joined delegate schema). Slice 5 adds the gateway API-server
  one-shot session policy (detects stored `source: "oneshot"` sessions and applies the same
  clarify drop + joined delegate schema) and tool-search connector-batch sentinel plus hosted
  connector search/describe/execute routes; plugin-projected toolset views still do not consult
  session surface source beyond what those adapters pass.
