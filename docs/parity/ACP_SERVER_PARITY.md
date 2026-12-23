# ACP Server Core and Client/Provider Seams Parity Notes

Upstream baseline: `403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`acp_adapter/{server,session,content,permissions,events,tools,auth,entry,modes,gateway_media,
gateway_server,gateway_reply,gateway_session_meta,provenance,edit_approval}.py`,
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
  `crates/sqlite/src/lib.rs`).
- **Prompt streaming**: `session/prompt` normalization, slash `/discard` recovery, busy-turn
  steering/queueing (bounded queue, drained after the active turn), native turn driving through the
  injectable runner seam, `session/update` notifications for `agent_message_chunk` (UUID
  `messageId` shared across a contiguous reply), tool call start/update (`tool_call`/
  `tool_call_update`, Hermes→ACP kinds, open calls closed `failed` on abort), usage aggregation,
  final-text exactly-once/remainder emission, `PromptResponse` `stopReason`
  (`end_turn`/`cancelled`/`refusal`) + `usage` counters. `session/cancel` cancels the active turn
  token and withdraws pending permission requests.
- **Permissions** (`crates/acp/src/permissions.rs`, `server.rs`): upstream-stable option ids/kinds
  (`allow_once`, `allow_session`, `allow_always`, `deny`, `deny_always`), once-only collapse for
  smart-denied/session-less gates, unique `perm-check-N` pending cards with `sessionUpdate:
  tool_call_update`, raw input/content, server→client `session/request_permission`, outcome mapping
  to `PromptChoice` with fail-closed unknown/dismissed outcomes, card close `completed`/`failed`,
  and an injectable `ApprovalPrompt` seam (`FnApprovalPrompt`, `CancelApprovalPrompt`,
  `AcpServerConfig::with_approval_prompt`) for hosts/tests. Clarify questions bridge through
  permission choices (bounded, skip/cancel aware).
- **Native-turn seam** (`crates/acp/src/runner.rs`): `AcpRunner`/`AcpTurnRequest` (including the
  stable `input_id`) with `ProfileTurnRunner` adapting `hermes-rpc`'s `ProfileBackend`
  (`platform="acp"`, optional fixture, existing `run_turn_steered_with_policy` native loop,
  SQLite sessions, prompts/approvals bridge). Tests inject scripted fake runners or use a fixture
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
  absolute-path and canonical-cwd confinement (symlink/traversal escape refused), UTF-8-sig
  decoding, upstream line/limit slicing, secret redaction on read, missing-file empty read,
  write size/NUL validation, secret/protected-filename denial, `HERMES_WRITE_SAFE_ROOT`
  enforcement, fail-closed approval-required mode, injected `FsCapability` trait
  (`LocalFsCapability` default), client-advertised `fs` capability routing over the wire, plus the
  client-side request handler/permission-cancel/stream collector in `client.rs`.
- **OpenAI bridge** (`crates/acp/src/bridge.rs`): tool spec flattening with allowlist, tool
  contract + schema sections, tool-choice hint, `<tool_call>`/bare-JSON extraction with span
  cleanup, missing-id synthesis, malformed-input tolerance, and prompt transcript formatting.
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
- `crates/acp/tests/native_loop.rs`: real `ProfileTurnRunner` + fixture native turn streaming,
  SQLite persistence `source=acp`, disconnect `acp_disconnect` stamp, fresh-server
  `session/load` history replay before response and reopen, persisted `session/list`.
- `crates/cli/tests/acp_cli.rs`: `--version`/`--check`/`--setup`/`--setup-browser` surfaces and
  spawned `hermes acp` stdio initialize/session/new/refusal/unknown-method/list/parse-error/EOF.
- `crates/cli/tests/command_parity.rs`: updated ACP expectations; other CLI parity tests unchanged.

Commands run with `CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target` after
touching crate sources:

- `cargo test -p hermes-acp`
- `cargo test -p hermes-cli --test acp_cli --test command_parity`
- `cargo test -p hermes-rpc`
- `cargo test -p hermes-sqlite --lib`

## Parity notes and documented gaps

- **Gateway ACP projection not ported**: the WebSocket gateway owner, `GatewayACPAgent` proxy
  snapshots/reattach, admission receipts/resolution, replay-gap recovery, multi-viewer permissions,
  gateway slash-command routing, catalog logical-session aliases and service-tier/model-picker
  inventory are absent. ACP runs in-process over the profile's native runner/SQLite store.
- **MCP / editor policy**: `mcpServers` arrays are accepted and ignored; editor edit-approval mode
  is stored/displayed but auto-approval policies are not enforced inside native tools (the mode is
  a session setting only). `--accept-hooks` is accepted and ignored.
- **Images/media**: normalization/sniffing/limits and OpenAI-shape parts are implemented, but the
  native turn loop is text-only, so runner prompts receive attachment headers/omission notes rather
  than multimodal model parts; image staging into the profile cache, remote image SSRF-guarded
  fetch and admission limits are not ported. Audio/other block types are rejected as unsupported.
- **Model picker**: `session/new`/`load` report the current route as a one-model fallback; live
  provider inventory, named custom catalog rows, gated model filters and provider-validated
  `session/set_model` switching are not ported. `session/set_model` updates the session's model
  label passed to the runner.
- **Session provenance/title/compression**: provenance meta is the minimal root shape (no
  compression-chain walk or head rotation events); session title updates/available-commands/
  usage_update notifications are not emitted; fork works for live in-memory sessions.
- **Lost-turn/unacked persistence**: retained prompt identities and lost-turn markers are
  in-memory (bounded), not persisted to the gateway authority; `session/load` replays SQLite
  history and reopens ended rows, but cross-process unknown-turn receipts are limited to the
  in-process marker plus persisted transcript.
- **Client/provider facade**: OpenAI bridge helpers and client request/stream seams are present,
  but the subprocess-spawning `ACPClient` OpenAI facade, provider profile registration,
  model-selection wire parsing and process lifecycle/reaping are not wired into `hermes-providers`.
- **Setup**: `--setup` invokes the existing `hermes model` picker on a TTY; `--setup-browser`
  (pinned Chromium install) remains an explicit parity error because browser_exec setup is not
  ported.
