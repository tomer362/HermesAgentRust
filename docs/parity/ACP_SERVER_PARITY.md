# ACP Server Core and Client/Provider Seams Parity Notes

Upstream baseline: `403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`acp_adapter/{server,session,content,permissions,events,tools,auth,entry,modes,gateway_media,
gateway_server,gateway_reply,gateway_session_meta,commands,model_catalog,provenance,edit_approval}.py`,
`agent/{acp_client,acp_openai_bridge}.py`, `hermes_cli/subcommands/acp.py`,
`gateway/session_acp_lifecycle.py`, plus `tests/acp_adapter/*`, `tests/agent/test_acp_*` and
`tests/agent/test_acp_openai_bridge.py`.

This slice is a bounded, coherent extension. Existing CLI/RPC/gateway behavior is preserved; the
only CLI change is the `hermes acp` entry point (and its parity test expectation). No vendor SDK is
bundled, no `unsafe` is used, and `PORT_SPEC` was not edited.

## Implemented

### New crate `crates/acp` (`hermes-acp`)

- **Protocol / transport** (`crates/acp/src/protocol.rs`, `crates/acp/src/server.rs`):
  newline-delimited JSON-RPC 2.0 over any async reader/writer (`serve_stdio`), bounded 16 MiB
  frames, parse/invalid-request/unknown-method errors, request/notification distinction,
  server→client request correlation and disconnect cancellation.
- **Lifecycle** (`server.rs`): `initialize` negotiates ACP protocol v1, advertises agent info
  (`hermes-agent`, package version), `loadSession`, image/embedded prompt capabilities,
  fork/list/resume session capabilities and auth methods (configured provider runtime method +
  `hermes-setup` terminal method with `args: ["--setup"]`); `authenticate` accepts the advertised
  provider/terminal setup method case-insensitively and rejects mismatches with `-32000`.
- **Sessions**: `session/new`, `session/load`, `session/resume`, `session/fork`, `session/list`
  (50-row pages, cursor = session id, cwd filter with canonical symlink-alias normalization),
  `session/set_mode`, `session/set_config_option` (including `edit_approval_policy` mapping to the
  Default/Accept Edits/Don't Ask modes), `session/set_model`. Table responses include `sessionId`,
  `modes` (`default`/`accept_edits`/`dont_ask` with upstream names/descriptions), current model
  fallback state, and `_meta.hermes.sessionProvenance`; `configOptions` is not advertised, matching
  the in-process upstream server. Load/resume replay persisted SQLite history via `session/update`
  **before** responding; persisted rows ended by a previous adapter process are reopened via
  `hermes_sqlite::reopen_session` (`crates/sqlite/src/session_resources.rs`, exported in
  `crates/sqlite/src/lib.rs`). Per-session route (model/provider), edit mode, reasoning/config
  values and title are persisted to the profile store (`set_session_route`,
  `merge_session_model_config` under `model_config["acp"]`, `set_session_title`) once the session
  row exists, and restored on `session/load`/`session/resume`; `session/list` reports live titles
  and `/title` rejects a duplicate title with the owning session id.
- **Prompt streaming**: `session/prompt` normalization, slash `/discard` recovery, busy-turn
  steering/queueing (bounded queue, drained after the active turn or a mutating slash command
  completes; concurrent prompts queue while a mutating `/reset`/`/compress`/`/model` holds the
  session command gate and are announced as `user_message_chunk` when drained), native turn
  driving through the injectable runner seam (model/provider/reasoning effort/title forwarded),
  `session/update` notifications for `agent_message_chunk` (UUID `messageId` shared across a
  contiguous reply), tool call start/update (`tool_call`/`tool_call_update`, Hermes→ACP kinds,
  open calls closed `failed` on abort), usage aggregation, final-text exactly-once/remainder
  emission, `PromptResponse` `stopReason` (`end_turn`/`cancelled`/`refusal`) + `usage` counters.
  `session/cancel` cancels the active turn token, records the interrupted prompt and withdraws
  pending permission requests across all viewers; idle text-only follow-ups and `/steer <guidance>`
  attach the cancelled request as `User correction/guidance after interrupt:` guidance, consuming
  it once (running `/steer` keeps steering the active turn).
- **Slash-command routing** (`crates/acp/src/commands.rs`, `server.rs`): `available_commands_update`
  is sent after `session/new|load|resume|fork` replies. Registered commands are answered locally
  and never submitted to the runner: `/help`, `/model [provider:model]`, `/tools`, `/context`,
  `/reset` (aliases `/new`/`/clear`), `/compress [here [N] | <focus>] [--preview] [--aggressive]`
  (real manual compression through the injectable `AcpRunner::compress` seam, delegating to the
  shared `ProfileBackend::compress`; preview/noop/aborted/compressed replies and history
  replacement, `--aggressive` refused by name), `/steer <text>` (injects into an active turn,
  otherwise submits), `/queue <prompt>` (queues while running, otherwise submits), `/usage`,
  `/status`, `/version`, `/title [name]` (persisted), `/undo [N]` (reports the removed message),
  `/retry` (refuses media/attachment transcripts fail-closed). Paths (`/etc/hosts is wrong`) and
  unknown `/words` still flow to the model. Idle-only commands answer with the busy notice while a
  turn runs; `/title` broadcasts `session_info_update` with provenance meta; `/tools` lists the
  compiled registry plus the session's editor MCP server names. `pre_command` payloads preserve
  the alias spelling (`alias_used`) while carrying the canonical `command`.
- **Model inventory, validation, context usage and service tier**
  (`crates/acp/src/model_catalog.rs`, `session_config.rs`, `server.rs`): session replies carry
  `configOptions` with the edit mode, model picker, reasoning-effort picker and — only when the
  current route supports fast mode — a five-value service-tier picker
  (`normal`/`fast`/`auto`/`cold`/`ultrafast`). The picker merges static canonical catalogs with
  cached/injected live rows (`ModelCatalogSource` / `AcpServerConfig::with_model_catalog`, default
  cached-only `provider_models_cache.json` with credential fingerprint checks, no network I/O),
  named `providers:` / `custom_providers:` catalogs (`custom:<slug>` choice ids, declared default
  plus per-model keys, authoritative-empty entries, credentialless endpoints skipped),
  generation-model filtering, semantic dedupe (`ollama` == `custom:ollama`) and Codex
  account-discovery gating (per-provider cap 200 rows). `session/set_model`,
  `session/set_config_option` (`model`, `reasoning_effort`, `service_tier`,
  `edit_approval_policy`), slash `/model` and `session/set_mode` share provider-validated
  `provider:model` parsing (configured `custom:<slug>` longest prefix, vendor-model colons kept,
  static short aliases, unknown provider / generation-model rejections as `-32602` with
  `data.details`); unsupported routes omit the tier picker and refuse direct picks.
  `session/set_model` refuses a busy turn with a typed `-32603` `session_busy` error (matching the
  upstream idle-switch rule). Prompt turns emit the Zed context indicator `usage_update` with the
  resolved context window (`model.context_length` → custom per-model `context_length` → offline
  provider lookup / 256K fallback) and occupancy estimate from the visible history plus last-turn
  usage (gated on a profile root). Attach-time (`session/new`/`load`/`resume`/`fork`) indicators are
  scheduled after the session reply and `available_commands_update`; `/compress` and `/reset`
  refresh the indicator from the replaced/cleared transcript. Streaming maps
  `TurnEvent::Reasoning` deltas to `agent_thought_chunk` with shared message ids, history replay
  maps persisted `todo` tool results to ACP `plan` updates, and `session_info_update` carries
  `updatedAt`; reusable builders live in `updates.rs` (`usage_update`, `session_info_update`,
  `plan_update_from_todo_result`).
- **Service-tier routing and persistence** (`crates/providers/src/fast_mode.rs`,
  `crates/config/src/model.rs`, `crates/acp/src/session_config.rs`, `server.rs`,
  `crates/rpc/src/backend.rs`): ACP `service_tier` words (`normal`/`fast`/`auto`/`cold`/
  `ultrafast`) are resolved through bounded route/model gating (Anthropic/OpenAI/xAI fast-mode
  models, first-party host checks, EU/US regional OpenAI hosts, per-model OpenAI Ultrafast) into
  the provider wire override (`priority`/`ultrafast`) and applied to the built main client.
  `cold` only applies while the session has no persisted history; `normal` clears a profile
  override. Profile `agent.service_tier` defaults populate the session picker when the session has
  no explicit pick; picker choices reflect the route (Ultrafast offered only for capable models,
  stale current values rendered unavailable) and explicit picks persist in the session
  `model_config` ACP config and restore across `session/load`/`resume` without rewriting
  `config.yaml` (matching upstream's session-scoped `config.set service_tier`).
- **Permissions** (`crates/acp/src/permissions.rs`, `server.rs`): upstream-stable option ids/kinds
  (`allow_once`, `allow_session`, `allow_always`, `deny`, `deny_always`), once-only collapse for
  smart-denied/session-less gates, unique `perm-check-N` pending cards with `sessionUpdate:
  tool_call_update`, raw input/content, server→client `session/request_permission`, outcome mapping
  to `PromptChoice` with fail-closed unknown/dismissed outcomes, card close `completed`/`failed`,
  and an injectable `ApprovalPrompt` seam (`FnApprovalPrompt`, `CancelApprovalPrompt`,
  `AcpServerConfig::with_approval_prompt`) for hosts/tests. Clarify questions bridge through
  permission choices (bounded, skip/cancel aware).
- **Pre-execution edit approval** (`crates/tools/src/edit_approval.rs`, `crates/acp/src/permissions.rs`,
  `server.rs`, `crates/rpc/src/backend.rs`): `AcpTurnRequest::edit_approval` carries the session
  mode policy (`ask` / `workspace_session` / `session`). `ProfileBackend` intercepts `write_file`
  and `patch` (replace + V4A, multi-file targets checked individually) before dispatch, builds an
  old/new diff proposal (read-only; malformed edits fail closed), auto-approves non-sensitive
  workspace/temp-dir edits under `accept_edits`/`dont_ask`, and always asks for sensitive targets
  (`.git`, `.ssh`, `.env*`, `id_rsa`, `id_ed25519`, symlink targets and literal `.git` link
  spellings; unresolvable symlinks fail closed). The permission card uses `kind: "edit"` with a
  `diff` content block (`path`/`oldText`/`newText`) and the stable two-option
  `allow_once`/`deny` menu; denial returns the upstream-shaped `Edit approval denied by ACP
  client; file was not modified.` tool error and leaves the file untouched. Hosts without an
  editor channel fail closed (`ApprovalDecision::EditDenied`); non-ACP RPC/CLI turns pass
  `edit_approval: None` and keep their existing approval behavior.
- **Permission quorum / multi-viewer routing** (`server.rs`): a pending approval card is offered to
  every attached viewer connection (prompt connection first, sorted viewer ids), the first valid
  answer settles the prompt once, and the card-close update broadcasts to all viewers. A viewer
  disconnect, JSON-RPC failure or withdrawn request does not deny while another viewer remains
  answerable; late answers after settlement are ignored, all-unavailable fails closed as
  `Unavailable`, timeout as `TimedOut`, and `session/cancel` withdraws pending requests on every
  connection. Pending cards are visible as credential-free `pending_permissions` rows
  (`session_id`, `tool_call_id`, `viewers`, `option_ids`) in `/api/acp/sessions` /
  `relay_snapshot`.
- **Native-turn seam** (`crates/acp/src/runner.rs`, `crates/rpc/src/backend.rs`):
  `AcpRunner`/`AcpTurnRequest` (including the stable `input_id` and `edit_approval` policy) with
  `ProfileTurnRunner` adapting `hermes-rpc`'s `ProfileBackend` (`platform="acp"`, optional
  fixture, existing `run_turn_steered_with_policy` native loop, SQLite sessions,
  prompts/approvals/edit-approval bridge). Tests inject scripted fake runners or use a fixture
  through the real native loop.
- **Content normalization** (`crates/acp/src/content.rs`): strict prompt-block parsing
  (`text`, `image`, `resource_link`, embedded `resource` with text/blob), base64/data-URL
  validation, `MAX_PROMPT_BLOCKS`/`MAX_ATTACHMENTS`/size caps, image sniffing (PNG/JPEG/GIF/WebP;
  declared MIME never overrides sniffed bytes; unsupported/size-capped images degrade to explicit
  `[Image omitted: ...]` text notes so the prompt still runs; invalid base64/unknown block types
  reject with `-32602`), file URI/Windows-drive path resolution (WSL `/mnt/<drive>` mapping on
  non-Windows), resource inlining with 512 KiB cap, binary omission, oversize truncation notes,
  embedded resource conversion, OpenAI string/multimodal-part payload shape and flattened
  text-loop text.
- **Filesystem capability seam** (`crates/acp/src/fs.rs`, `server.rs`,
  `crates/acp/src/client.rs`): `FsBridge` for `fs/read_text_file`/`fs/write_text_file` with
  absolute-path and canonical-cwd confinement (symlink/traversal escape refused, including a
  missing read target whose nearest existing ancestor must canonicalize inside the session cwd),
  UTF-8-sig decoding, upstream line/limit slicing, secret redaction on read, in-cwd missing-file
  empty read, write size/NUL validation, secret/protected-filename denial,
  `HERMES_WRITE_SAFE_ROOT` enforcement, fail-closed approval-required mode, injected
  `FsCapability` trait (`LocalFsCapability` default), client-advertised `fs` capability routing
  over the wire, plus the client-side request handler/permission-cancel/stream collector in
  `client.rs`.
- **Terminal capability bridge and client projection** (`crates/acp/src/terminal.rs`,
  `client.rs`, `server.rs`): `TerminalBridge` implements `terminal/create|output|wait_for_exit|
  kill|release` behind explicit client capability (`ClientCapabilities::initialize_params`;
  `initialize` captures `clientCapabilities.terminal`). Safety boundaries: direct exec (no shell),
  absolute canonical `cwd` confined to the session root, inherited safe-env allowlist with
  loader-hook (`LD_*`/`DYLD_*` etc.) denial, bounded args/env/output (`outputByteLimit` clamped,
  truncation flag, readers drained/joined), 16-terminal cap, bounded waits, and kill/reap on
  `release`/registry drop. On Unix each terminal child is spawned as its own process-group leader
  (`process_group(0)`); `terminal/kill`, `terminal/release` and registry drop signal the whole
  group (`killpg` TERM/KILL) so background descendants cannot outlive the direct child (Windows
  falls back to `taskkill /T /F` plus child kill). `handle_server_request` stays fs-only fail-closed; the new
  `handle_server_request_with_capabilities` routes terminals only when a bridge is supplied
  (`terminal_unavailable` otherwise). `SessionUpdateProjection` folds streamed text/thought/tool
  calls, user message chunks, native plan entries, command catalog, mode/config/title/updatedAt/
  usage updates and relay gap/end markers; typed
  `-32601` errors carry `data.kind = "unsupported_method"` + method/surface (client
  unsupported requests, server unknown methods), and busy/model errors carry `session_busy`.
- **Clarify elicitation** (`crates/acp/src/elicitation.rs`, `server.rs`): clients advertising
  `elicitation.form` (v1 `clientCapabilities` or v2 `capabilities`) receive canonical
  `elicitation/create` form requests (`build_clarify_elicitation`) for clarify, with
  accept/decline/cancel parsing and undelivered handling; other clients keep the permission-card
  fallback untouched.
- **Plugin lifecycle hooks** (`runner.rs`, `server.rs`): `AcpRunner::invoke_hook` (default
  no-op, `ProfileTurnRunner` delegates to `ProfileBackend::invoke_hook`) fires
  `on_session_open` on `session/new|load|resume|fork` (`platform="acp"`, reason/cwd),
  `pre_command` for local slash commands (canonical `command` + `alias_used` + `args_raw`),
  `on_session_reset` for `/reset`/`/new`/`/clear` (`reason="new_session"` with old/new ids), and
  `on_session_finalize` with `reason="acp_disconnect"` when a detached session ends; profile
  plugin/shell-hook composition and `--accept-hooks` continue through the shared runtime.
- **MCP server pass-through** (`editor_mcp.rs`, `runner.rs`, `server.rs`,
  `crates/rpc/src/backend.rs`, `crates/tools/src/mcp/session.rs`): validated editor `mcpServers`
  now retain parsed server specs (`EditorMcpServer`, credential-redacted `Debug`) in session
  state, pass them on `AcpTurnRequest::mcp_servers`, and `ProfileTurnRunner` converts them to
  profile `ServerConfig` entries for `TurnRunRequest::mcp_servers`. The backend merges these
  session-local servers into its MCP selection for the turn only
  (`session_tools_with_context_and_servers`), still respecting profile `disabled_toolsets`;
  public responses/snapshots keep only names/fingerprint/transport metadata.
- **OpenAI bridge** (`crates/acp/src/bridge.rs`): tool spec flattening with allowlist, tool
  contract + schema sections, tool-choice hint, `<tool_call>`/bare-JSON extraction with span
  cleanup, missing-id synthesis, malformed-input tolerance, and prompt transcript formatting.
- **Subprocess ACP client / provider facade** (`crates/acp/src/provider_client.rs`):
  `AcpClient` resolves launch command/args from profile defaults and env-code fallbacks
  (`resolve_launch`, shell-word splitting, child `HOME` resolution), probes `--acp` support
  tri-state with a cached help probe, and runs each request in a short-lived `initialize` →
  `session/new` → request session over the injectable `AcpProcess`/`AcpProcessSpawner` seam
  (production `SystemProcessSpawner` pipes stdio, pumps a bounded stderr tail, enforces the
  whole-session deadline, reports crash text/early-exit vendor hooks, enforces a 16 MiB line cap,
  and kills/reaps the child on every exit path). Server→client requests are answered fail-closed
  (`session/request_permission` cancelled, unknown methods `-32601`, `fs/*` confined/redacted via
  the shared fs bridge and denied during model discovery). `list_models`/`session_model_ids`
  parse v1 `configOptions` model options and legacy `models.availableModels` with vendor
  `model_entry_disabled` filtering; `model_selection_request_with` sends stable
  `session/set_config_option` or legacy `session/set_model` (rejecting unknown/disabled ids and
  the placeholder, degrading malformed payloads to the session default). The OpenAI facade
  (`complete`, `create_chat_completion`) forwards tools through the bridge, extracts tool calls,
  and returns completion JSON or the two-chunk stream shape. The facade is exported from
  `hermes-acp`; wiring a concrete `external_process` profile into `hermes-providers` remains a
  host/config integration step.
- **Logging** (`crates/acp/src/logging.rs`): stderr-only `AcpLogger` with timestamped levels and
  shared credential redaction (`redact_sensitive_text(..., force=true)`); server diagnostics never
  write to stdout.
- **Unacked identity / reattach basics**: bounded per-session retained prompt identity
  (`input_id` reused for an identical retry after an un-delivered response; cached completed
  result replayed without a second turn; other session work retires it), lost-turn markers that
  survive disconnect cleanup, reattach `session/load`/`session/resume` unknown-execution notice
  naming `/discard <id>` and `hermes sessions discard <session>`, prompt refusal until
  `/discard <id>` clears it, and disconnect cleanup cancelling turns, dropping pending requests,
  clearing in-memory sessions, recording active lost turns and stamping
  `end_reason=acp_disconnect` in SQLite.
- **CLI entry** (`crates/cli/src/acp_cmd.rs`, `crates/cli/src/main.rs`, `crates/cli/Cargo.toml`):
  `hermes acp --version`, `--check` (`Hermes ACP check OK`), `--setup` (interactive `hermes model`
  picker on a TTY, deterministic instruction otherwise), `--setup-browser` explicit parity error,
  and default stdio server backed by `ProfileTurnRunner` with the selected profile root, stderr
  redacted logger and clean EOF shutdown.

### Gateway ACP WebSocket relay and editor MCP depth
- **WebSocket relay route** (`crates/gateway/src/api_server/dashboard/acp.rs`,
  `crates/gateway/src/api_server/dashboard/{mod,ws}.rs`): authenticated `/api/acp` upgrade
  (single-use dashboard ticket scoped to `socket=acp`, deployment token/cookie/bearer, served
  profile only, 16-connection cap) bridges each socket through `serve_stdio` to one shared
  `hermes_acp::AcpServer`. `/api/acp/sessions` exposes the credential-free relay snapshot
  (`object`, replay epoch, connections, sessions/viewers/replay/editor MCP, mode/model/provider,
  pending permissions) with bounded `limit` (default 100, max 200)/`offset` pagination
  (`total`/`limit`/`offset`/`has_more`, 400 `invalid_query` on malformed values), and
  `/api/acp/sessions/{session_id}` returns one live session row plus the relay `replay_epoch` or a
  404 `acp_session_not_found` payload (both routes share the dashboard auth gate).
- **Multi-viewer admission and lifecycle** (`crates/acp/src/server.rs`): multiple connections
  attach as viewers to sessions via `session/new|load|resume|fork|prompt`; `session/update`
  frames broadcast to every viewer with monotonic `_meta.hermes.seq` + `replayEpoch`; one
  viewer leaving keeps a session live while the last viewer leaving cancels idle work, records
  lost turns, removes replay state, stamps `end_reason=acp_disconnect` and emits
  `session/ended` to remaining connections. Permission/clarify prompts route to the active
  prompt connection or an attached viewer and card-close updates broadcast.
- **Replay and replay-gap** (`crates/acp/src/server.rs`): bounded per-session replay ring
  (`RelayReplayLimits`, default 512 events / 4 MiB, configurable). `session/load`/`resume`
  accepts `lastSeenSeq` (or `_meta.hermes.lastSeenSeq`/`lastSeq`): retained updates replay
  directly; evicted or ahead watermarks emit `session/replay_gap` with requested/oldest/latest
  seq and fall back to full history replay; response `_meta.hermes.relay` reports
  `replayEpoch`/`latestSeq`.
- **Editor MCP validation / ACL seam** (`crates/acp/src/editor_mcp.rs`, `server.rs`):
  `mcpServers` on new/load/resume/fork validates stdio/http/sse specs (≤16 servers, ≤65 536
  canonical bytes, unique names, required command/url, http(s) URLs), retains names + canonical
  SHA-256 fingerprint in public metadata (never argv/env/header values), parses credential-redacted
  `EditorMcpServer` specs for runner pass-through, refuses mismatched attach with
  `acp_mcp_policy_conflict`, treats absent/`[]` on attach as keep-existing, supports idle-only
  `session/set_editor_mcp`, and can be disabled with `with_editor_mcp_allowed(false)`.
- **Tests**: `crates/acp/tests/relay.rs` (two-viewer broadcast/replay/gap, last-viewer end
  notification, MCP validation/conflict/idle update, cancel across viewers);
  `crates/acp/tests/permission_quorum.rs` (multi-viewer first-answer settlement, late-answer
  ignore, disconnect-and-second-viewer answer, cancel withdrawal across viewers);
  `crates/acp/tests/slash_config.rs` (advertised slash commands, local command replies and
  routing of paths/unknown commands, model/provider switches, title/undo/retry, model inventory,
  configOptions, service-tier picker/validation/notifications and unsupported-route refusal);
  `crates/acp/tests/terminal.rs` (terminal run/wait/output truncation/cwd+env safety/kill/release/
  concurrency cap, client capability gating + typed `-32601`, projection of streamed/tool/mode/
  config/usage/relay events); `crates/acp/tests/lifecycle.rs` (ACP plugin lifecycle hooks for
  new/load/resume/fork/slash/disconnect, MCP spec pass-through with secret-redacted Debug and
  response/snapshot); `crates/acp/tests/elicitation.rs` (`elicitation/create` form clarify
  round trip and permission-card fallback); `crates/acp/tests/controls.rs` (interrupt rewrite for
  follow-up/idle `/steer`, mutating command gate + queued drain, `/compress` success/refusal and
  runner seam, alias hook payloads, reset hook, title/undo/retry/MCP-tools fidelity, live list
  title); `crates/acp/tests/native_loop.rs` also covers persisted mode/model/config/title across a
  fresh server load; `crates/acp/tests/edit_approval.rs` (default ask card diff/options and
  allow-once write, accept_edits auto-approval, sensitive-path ask + denial transcript);
  `crates/acp/tests/model_usage.rs` (live/custom catalog rows, validation rejections, switched
  turn route, context-window usage_update); `crates/acp/tests/client_facade.rs` (launch/probe/
  model-selection contracts, list_models filtering + fs discovery denial, prompt permission/fs
  handling, OpenAI completion/stream tool deltas, concurrent session reaping, spawn/auth/exit/
  timeout errors); `crates/acp/tests/terminal.rs` also covers Unix process-group descendant
  reaping;
  `crates/gateway/src/api_server/dashboard/acp.rs` loopback WS/HTTP (ticket scoping both ways,
  handshake, invalid/valid MCP, snapshot, paginated query limits/invalid query, session detail/
  404/auth, viewer detach, auth gate).

## Deterministic tests

All tests use loopback duplex stdio, scripted runners/fixtures, channels/timeouts (no wall-clock
sleeps) and cross-platform path helpers.

- `crates/acp/src/server.rs` unit tests: unacked identity retry/cache/dedupe, lost-turn refusal +
  `/discard`, injectable fs capability seam.
- `crates/acp/tests/stdio.rs`: initialize capabilities/auth methods, session/new response/modes/
  models/meta, prompt streaming + tool updates + usage + message ids, stable session settings,
  cancel while running, permission round-trip/close card, cancelled permission deny, injected
  approval prompt bypass, content boundaries over stdio (unsupported image degrade, supported
  image note, invalid base64 rejection, resource link inline, unknown block type, unknown method,
  parse error), disconnect cleanup + lost marker, reattach unknown notice + discard + recovery,
  client fs capability routing, session/load unknown/resume/fork/redaction logging basics.
- `crates/acp/tests/seams.rs`: fs confinement/redaction/slicing/safe-root/protected writes/symlink
  escape, client request handler invariants, stream collector, OpenAI bridge prompt/parse tests,
  declared-MIME image OpenAI shape, logging redaction.
- `crates/acp/src/model_catalog.rs` / `crates/tools/src/edit_approval.rs` unit tests: catalog
  merge/dedupe/custom slug roundtrip/validation/context window; proposal building, workspace/temp/
  sensitive/multi-file/symlink/literal `.git` auto-approval policy, malformed patch fail-closed.
- `crates/acp/tests/edit_approval.rs`, `model_usage.rs`, `client_facade.rs`, and the Unix
  descendant-reaping case in `terminal.rs` as listed above.
- `crates/acp/tests/native_loop.rs`: real `ProfileTurnRunner` + fixture native turn streaming,
  SQLite persistence `source=acp`, disconnect `acp_disconnect` stamp, fresh-server
  `session/load` history replay before response and reopen, persisted `session/list`.
- `crates/acp/tests/media_staging.rs`: profile image cache staging/sniffed extension and MIME,
  remote fetch seam success/failure degradation, 10-image admission limit rejection, content
  normalization remote refs, default SSRF-guarded loopback refusal; `crates/acp/tests/session_meta.rs`:
  attach-time/compress/reset `usage_update` scheduling, service-tier picker/request/persist/reload,
  compression-chain provenance walk and runner head-rotation `session_info_update`;
  `crates/acp/src/staging.rs` unit test; provider fast-mode unit tests
  (`crates/providers/src/fast_mode.rs`); config service-tier parse and RPC backend profile/request/
  cold-window service-tier resolution tests.
- `crates/cli/tests/acp_cli.rs`: `--version`/`--check`/`--setup`/`--setup-browser` surfaces and
  spawned `hermes acp` stdio initialize/session/new/refusal/unknown-method/list/parse-error/EOF.
- `crates/cli/tests/command_parity.rs`: updated ACP expectations; other CLI parity tests unchanged.

Commands run with `CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target` after
touching crate sources:

- `cargo test -p hermes-acp`
- `cargo test -p hermes-tools --lib edit_approval`
- `cargo test -p hermes-cli --test acp_cli --test command_parity`
- `cargo test -p hermes-rpc`
- `cargo test -p hermes-sqlite --lib`
- `cargo fmt --check` and workspace `cargo clippy` (with `CARGO_INCREMENTAL=0`).

## Parity notes and documented gaps

- **Gateway ACP projection gaps**: the `/api/acp` relay now provides WebSocket attach, multi-viewer
  broadcast, bounded replay/replay-gap, session end notifications, editor MCP validation,
  session detail/snapshot projection (mode/model/provider/editor MCP) and lifecycle hooks.
  Still absent: upstream `acp_adapter/gateway_server.py`'s full projection over the
  `tui_gateway` RPC surface (`session.resume` snapshots/admission receipts, owner `slash.exec`/
  mutation forwarding, live model-catalog/service-tier reads and profile persistence, logical-
  session aliases, logical `session/load` transcript replay policy across restarts). ACP stdio
  runs in-process over the profile's native runner/SQLite store; multi-viewer permission quorum
  settlement is implemented in-process above (`pending_permissions` is exposed in the relay
  snapshot).
- **MCP / editor policy**: editor `mcpServers` are validated/fingerprinted, attach conflict
  fenced, and passed through to the runner/native backend as session-local MCP selections for the
  turn (respecting `disabled_toolsets`); background/late MCP discovery, credential-reference
  persistence and OAuth flows for editor-supplied servers are not ported. Editor edit-approval
  policies (`ask`/`accept_edits`/`dont_ask`) are enforced before native `write_file`/`patch`
  dispatch through the ACP edit approval seam (sensitive paths always ask). `hermes acp
  --accept-hooks` is propagated through `ProfileTurnRunner` into the plugin/shell-hook runtime;
  live allowlist sync remains a gap across CLI/gateway.
- **Images/media** (`crates/acp/src/content.rs`, new `crates/acp/src/staging.rs`,
  `server.rs`, `runner.rs`, `crates/rpc/src/backend.rs`): normalization/sniffing/limits and
  OpenAI-shape parts are implemented, and editor prompt images (inline data URLs and remote
  `http(s)` URLs) are staged into `<profile>/cache/images` as content-addressed, sniffed-extension,
  owner-only files. The upstream admission cap (10 images) is enforced as invalid params; the
  client-declared MIME never chooses the staged extension/type; unsupportable remote/inline bytes
  degrade to explicit text notes. Remote fetches go through the injectable
  `RemoteImageFetcher` seam; the default uses the shared SSRF/pinned-DNS/redirect/size guarded
  media downloader and an unreachable/unsafe URL keeps the URL text note instead of failing the
  prompt. Staged `{path, mime_type, bytes}` metadata rides on `AcpTurnRequest::attachments` /
  `TurnRunRequest::attachments` to runners. The native turn loop remains text-only, so model
  requests receive attachment headers/omission notes rather than multimodal parts; audio/other
  block types are rejected as unsupported.
- **Model picker**: `session/new`/`load` expose the current route plus static/cached-injected live
  provider catalogs (capped at 200 rows per provider), named custom endpoints, semantic
  `ollama`/`custom:ollama` dedupe, Codex account-discovery gating, route-gated service-tier
  choices and provider-validated switching; the default catalog source is cache-only, so a host
  wanting freshly fetched live `/models` must inject a `ModelCatalogSource` (network discovery is
  not performed inside `hermes-acp`). Model, reasoning and service-tier selections are
  session-scoped; service-tier values flow into the native model request params and session
  `model_config` persistence (and profile `agent.service_tier` is read as the default), while
  explicit ACP picks do not rewrite profile `config.yaml`. Model catalog rows from upstream's
  full inventory (pricing/capability decoration, provider enablement filters beyond configured
  entries) remain bounded.
- **Session provenance/title/compression** (`crates/acp/src/provenance.rs`, `server.rs`):
  `_meta.hermes.sessionProvenance` walks the profile SQLite `session_metadata` compression chain
  (bounded 100-row walk, `end_reason = "compression"` parents counted as depth, delegate/branch
  parents not counted) to report root/parent/current Hermes ids, `sessionKind`
  (`root`/`continuation`) and `compressionDepth`; a runner `TurnEvent::Committed` head rotation
  updates the session head and emits `session_info_update` carrying `previousHermesSessionId` plus
  `reason`/`creatorKind = "compression"`. `available_commands_update`, `/title`
  `session_info_update`, `config_option_update`, prompt-time and attach-time context
  `usage_update`, and `/compress`/`/reset` context-indicator refreshes are emitted (`/tools` lists
  the compiled registry plus editor MCP names rather than per-session toolsets). Fork works for
  live in-memory sessions; `/compress` delegates to the runner's shared manual compression
  implementation.
- **Session provenance/title/compression/media follow-ups**: compression provenance is derived
  from profile SQLite rows and runner-reported head rotations, but `/compress` itself remains
  in-place (no session split/new row); native multimodal request bodies are not emitted because
  the loop is text-only; live `/models` fetch and pricing/capability row decoration remain
  host/config integration gaps.
- **Lost-turn/unacked persistence**: retained prompt identities and lost-turn markers are
  in-memory (bounded), not persisted to the gateway authority; `session/load` replays SQLite
  history and reopens ended rows, but cross-process unknown-turn receipts are limited to the
  in-process marker plus persisted transcript.
- **Client/provider facade**: the subprocess-spawning `AcpClient` facade, injectable
  process/probe seams, model-selection wire parsing, OpenAI completion/stream projection and
  per-session process reaping live in `crates/acp/src/provider_client.rs`; concrete
  `external_process` provider profile registration/wiring into `hermes-providers` (and its
  OpenAI-client trait adapter) remains a host integration gap. Terminal bridge process-group tree
  reaping is implemented on Unix (and `taskkill /T /F` fallback on Windows); terminal output/exit
  polling uses small bounded sleeps shared with the existing bridge. Plugin lifecycle hooks
  (`on_session_open`, `pre_command`, `on_session_reset`, `on_session_finalize`) are wired on the
  ACP server; other plugin hooks remain via the shared `TurnHooks`/`ProfileHookRuntime` layers
  documented in `plugins/GAPS.md`. ACP edit-approval policies are enforced for native
  `write_file`/`patch`; subagent/nested tool dispatch inherits its host dispatcher policy.
- **Setup**: `--setup` invokes the existing `hermes model` picker on a TTY; `--setup-browser`
  (pinned Chromium install) remains an explicit parity error because browser_exec setup is not
  ported.
