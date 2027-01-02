# Reasoning display channel, provider thinking parity and replay

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/anthropic_thinking_policy.py`, `agent/anthropic_thinking_replay.py`,
`agent/reasoning_summaries.py`, `agent/reasoning_timeouts.py`,
`agent/thinking_timeout_guidance.py`, `agent/chat_completion_helpers.py`,
`agent/transports/codex.py`, `agent/codex_runtime.py`,
`agent/anthropic_adapter.py`, `agent/anthropic_endpoints.py`,
`agent/bedrock_adapter.py`, and the display/gateway/TUI rendering paths in
`hermes_cli/cli_stream_mixin.py`, `hermes_cli/cli_chat_turn_mixin.py`,
`hermes_cli/cli_commands_mixin.py`, `tui_gateway/agent_callbacks.py`,
`tui_gateway/methods_config_set.py`, and
`gateway/platforms/api_server_openai_routes.py`. Current Rust seams inspected:
`crates/contracts/src/lib.rs`, `crates/runtime/src/lib.rs`,
`crates/providers/src/model.rs`, `crates/providers/src/model/{anthropic*,bedrock,responses*,reasoning_replay}.rs`,
`crates/config/src/model.rs`, `crates/cli/src/{interactive,main}.rs`,
`crates/tui/src/{app,protocol,ui}.rs`, `crates/rpc/src/server.rs`,
`crates/gateway/src/api_server/{mod,responses,runs,sessions}.rs`.

This slice adds a bounded display-only reasoning channel and tightens provider
thinking/replay parity. The committed assistant response, durable transcript
shape for text-only turns, and existing thinking/signature replay tests are
preserved.

## Implemented

### Reasoning channel and events

- `TurnEvent::Reasoning { delta }` (`crates/contracts`) is a display-only
  streamed reasoning delta; `TextOutput::push_reasoning` never appends to the
  committed response or durable row. Runtime emits a reasoning event once from
  a reply's persisted carrier when an adapter did not stream one (covers
  scripted/fixture models and buffered providers).
- `crates/contracts/src/reasoning.rs` extracts readable reasoning text from all
  persisted carrier shapes (private imported carrier, Anthropic
  `thinking`/`redacted_thinking`, Responses `reasoning` summaries,
  Chat Completions `reasoning_details`), skipping opaque `signature`/`data`/
  `encrypted_content` bytes and redacted blobs.
- Chat Completions (`crates/providers/src/model.rs` + `reasoning_stream.rs`)
  reads and persists `reasoning_content`/`reasoning` and structured
  `reasoning_details` for buffered and streamed replies. Consecutive
  `reasoning.text`/`reasoning.summary` fragments merge per block and backfill
  `signature`/`id`/`format`/`index`; summary parts opening a closed bold
  heading get the upstream blank-line boundary on both live display and the
  persisted readable mirror. Live display prefers detail text over the plain
  mirror without double counting.
- Anthropic Messages emits `thinking` deltas (buffered reply blocks and
  streamed `thinking_delta`s) on the reasoning channel while `redacted_thinking`
  blocks remain in the signed replay carrier without exposing opaque bytes.
- Responses API emits reasoning summary/text deltas
  (`response.reasoning_summary_text.delta` / `response.reasoning_text.delta`)
  with `summary_index` blank-line boundaries, pushes buffered summary items, and
  captures summary-only reasoning items in the persisted carrier (still
  replay-skipped unless encrypted).
- Bedrock Converse emits readable `reasoningContent` text on the channel for
  buffered and streamed replies and persists signed/redacted thinking details
  plus the `bedrock.native_assistant` issuer stamp.

### Reasoning display configuration and surfaces

- `crates/config/src/display.rs` parses `display.show_reasoning` (default true),
  `display.reasoning_full` (default false), and per-platform
  `display.platforms.<name>.show_reasoning` overrides tolerantly; exposed as
  `ModelConfig::display`.
- CLI (`crates/cli/src/{main,interactive}.rs`): `chat`/one-shot and interactive
  turns re-read the display config each turn (so `/reasoning show|hide|full|clamp`
  takes effect immediately). Shown reasoning renders as a `[thinking]` block in
  plain output and as `{"type":"reasoning","delta":...}` JSON events;
  `display.show_reasoning: false` suppresses the channel on both surfaces while
  keeping the answer/replay unchanged.
- TUI (`crates/tui`): parses `reasoning.delta` frames, streams reasoning above
  the assistant answer in a muted `thinking ›` block, and keeps the completed
  block with its assistant entry.
- RPC (`crates/rpc/src/server.rs`): emits `reasoning.delta` only while the live
  session's `show_reasoning` is on; `config.get reasoning` reports `display`
  (`show`/`hide`), `config.set reasoning show|hide|full|clamp` updates the live
  flag and persists `display.show_reasoning` / `display.reasoning_full`, and
  legacy effort-level switching is unchanged. `config.get/set show_reasoning`
  covers direct boolean toggles.
- Gateway (`crates/gateway/src/api_server/{mod,responses}.rs`): streaming chat
  completions emit `delta.reasoning_content`; buffered chat includes
  `message.reasoning_content` from the persisted assistant row. Streaming
  Responses emits the canonical reasoning item/summary event family
  (`response.output_item.added`, `response.reasoning_summary_part.added`,
  `response.reasoning_summary_text.delta/done`,
  `response.reasoning_summary_part.done`, `response.output_item.done`) opened
  per thinking burst and closed before text/tool items; buffered Responses
  returns completed `reasoning` output items before messages. All are gated by
  `display.show_reasoning` / platform override read at turn preparation.

### Storage-boundary redaction, stored-history TUI projection and gateway run events

- `crates/contracts/src/reasoning.rs` adds `redact_reasoning_items`: copy-on-write redaction of
  unsigned reasoning mirrors (`reasoning`/`reasoning_content`, unsigned `reasoning.text`/
  `reasoning.summary`/`thinking` details and unsigned Responses summary-only items) while signed
  or opaque entries (`signature`, `encrypted_content`, `data`) stay byte-exact.
  `ReliabilityPolicy::reasoning_redactor` applies it before assistant rows and tool-intent rows
  are appended to the session; CLI chat/one-shot/cron, gateway API-server/Responses/runs/session
  chat and background review pass
  `hermes_tools::redact::reasoning_redactor_for_profile` (gated by `security.redact_secrets` /
  `HERMES_REDACT_SECRETS`, vault values always scrubbed), and the RPC profile backend attaches the
  same redactor to its configured policy. Those hosts now enter the turn loop through
  `run_turn_with_policy` / `run_turn_steered_with_policy` with legacy ladder defaults.
- RPC `project_messages` forwards readable reasoning (`reasoning` field) on assistant rows,
  including reasoning-only tool-call rows. The TUI parses stored `reasoning`, populates
  `reasoning_by_entry` on create/resume/compress projections, and renders completed/stored blocks
  clamped to 10 lines with upstream's
  `... (N more lines — /reasoning full to show)` tail. `config.get reasoning` reports
  `reasoning_full`; the TUI reads it on connect and handles `/reasoning full|all|clamp|collapse|
  short` through `config.set reasoning` (RPC `slash.exec /reasoning show|hide|full|clamp` also
  routes through `config.set`). Live streaming reasoning keeps all lines until completion.
- Gateway `/v1/runs` emits a sequenced `reasoning.delta` event (`text` field) gated by the turn's
  prepared `display.show_reasoning`; delta events no longer overwrite run `last_event`. The
  embedded dashboard session chat stream (`/api/sessions/{id}/chat/stream`) emits the same
  `reasoning.delta` SSE event, and `dashboard.js` renders it in a muted reasoning block above the
  assistant message.

### Provider betas, signature recovery and Bedrock filtering

- Anthropic Messages sends the upstream common betas
  (`interleaved-thinking-2025-05-14`, `fine-grained-tool-streaming-2025-05-14`)
  on every request, adds `context-1m-2025-08-07` on Azure Foundry, removes the
  tool-streaming/1M betas on MiniMax Anthropic endpoints, and keeps OAuth-only
  betas on OAuth/subscription Bearer requests.
- Anthropic rejected-signature recovery: a 400 carrying a thinking-signature or
  redacted-thinking rejection fingerprints every signed/redacted block in the
  request, retries once with those blocks stripped from the request copy (or
  strips all thinking when none were signable), and remembers the fingerprints
  in-memory so later requests on the same client keep them suppressed without
  mutating canonical history.
- Bedrock Converse replay policy mirrors upstream per target model: Claude
  (`signed`) gets signed thinking/redacted blobs verbatim; DeepSeek-R1/Kimi K3
  (`strip`) drop prior reasoning but replay the in-flight loop; OpenAI GPT-6
  (`issuer`) replays only its own stamped turns; other models (`unsigned`) get
  readable text only on prior turns and captured blocks in the loop. Foreign
  issuers do not leak sealed reasoning to Claude; unresolved profile ARNs stay
  unknown rather than foreign. Bedrock requests carry Claude
  `thinking`/`output_config` (manual budgets also temperature 1, boosted
  `maxTokens` and `anthropic_beta: ["interleaved-thinking-2025-05-14"]`) or
  Nova 2 `reasoningConfig` in `additionalModelRequestFields`; redacted-content
  `ValidationException` retries once with redacted blocks stripped.
- `crates/runtime/src/reasoning_timeout.rs` ports the reasoning stale-timeout
  floor table/slug matching (`get_reasoning_stale_timeout_floor`),
  `is_thinking_timeout`, and `build_thinking_timeout_guidance`. CLI turn
  failures that are transport timeouts on a known reasoning model append the
  guidance to the error.

### Durable rejected-thinking suppression, beta recovery and Responses commentary

- `crates/providers/src/model/rejected_thinking.rs` adds the session-scoped
  `RejectedThinkingStore` trait plus `ProfileRejectedThinkingStore`: fingerprints are persisted as
  sorted strings under `session_metadata.model_config._anthropic_rejected_thinking` using the
  existing sqlite `session_model_config` / `merge_session_model_config` helpers (missing rows are
  no-ops, persistence failures stay silent). `Messages` loads persisted fingerprints lazily once
  per session (`set_session_scope`), clears stale in-memory state when the session changes, and
  saves newly rejected fingerprints on a signature 400. CLI chat/one-shot/interactive, gateway
  API-server chat/Responses and the RPC profile backend attach the profile store via
  `ChatModel::with_profile_rejected_thinking`; canonical history is still never mutated.
- Anthropic beta recovery: a 400 whose error names the long-context beta as not yet available on an
  OAuth request marks the client to omit `context-1m-2025-08-07` and retries once; fast-mode
  requests on non-third-party Anthropic endpoints add `fast-mode-2026-02-01`; a 429 with
  `anthropic-fast-{input,output}-tokens-limit: 0` on a `speed: "fast"` request marks fast mode
  unavailable for that client, removes `speed`, and retries once at standard speed.
- Responses `phase=commentary` / `analysis` message items now route to the reasoning channel in
  both buffered and streamed replies (streamed deltas are matched by `item_id`/`output_index`
  phase; final-answer text stays clean), while the exact message item keeps its phase in the
  persisted carrier for replay. `contracts::reasoning::reasoning_text` reads commentary/analysis
  message items (and storage redaction masks their text); `display.show_commentary` is parsed
  tolerantly (default true) alongside the reasoning display fields.

## Tests

- Extended `crates/runtime/tests/reliability.rs`: injected reasoning redactor masks unsigned
  mirrors while preserving signed/encrypted blobs; no redactor leaves carriers verbatim.
- Unit tests in `contracts::reasoning` (redaction copy-on-write/signed preservation/identity),
  `tools::redact` (profile preference gate), `rpc::server::reasoning_projection_tests`
  (`project_messages` reasoning forwarding/skipping opaque bytes).
- Extended `crates/tui/tests/reasoning_display.rs`: stored-history reasoning projection + 10-line
  clamp, persisted `reasoning_full` config, `/reasoning full|clamp` toggles.
- Extended `crates/gateway/src/api_server/dashboard/chat_runtime_tests.rs`: dashboard chat SSE
  and `/v1/runs` reasoning events (including display-off suppression) plus dashboard.js needle.
- Extended `crates/rpc/tests/gateway.rs`: `config.get reasoning` `reasoning_full`, full/clamp
  persistence and `slash.exec /reasoning clamp`.
- New `crates/cli/tests/reasoning_display.rs`: streamed Chat Completions
  `reasoning_details` summary boundaries, durable replay mirror, CLI
  `show_reasoning` gating across plain/JSON, Responses streamed summary
  boundaries and buffered summary-only reasoning item, and Anthropic streamed
  thinking channel isolation.
- New `crates/cli/tests/bedrock_reasoning.rs`: CLI Bedrock thinking request
  fields plus streamed reasoning event, and redacted-reasoning rejection strip
  and single retry.
- New `crates/cli/tests/reasoning_gateway.rs`: gateway streamed/buffered chat
  `reasoning_content`, streamed/buffered Responses reasoning item/event family,
  and `display.show_reasoning: false` suppression across all four surfaces.
- New `crates/tui/tests/reasoning_display.rs`: `reasoning.delta` live and
  completed rendering.
- Extended `crates/rpc/tests/gateway.rs`: fixture reasoning event plus
  `config.get/set reasoning` display round trip and suppression on later turns.
- Extended `crates/cli/tests/anthropic_thinking.rs`: common/fine-grained beta
  expectations and rejected-signature strip/retry through a tool loop.
- Unit tests in `contracts::reasoning` (commentary carrier read/redaction),
  `config::display` (`show_commentary` default/parse),
  `providers::model::rejected_thinking` (sqlite round trip/missing row),
  `providers::model::anthropic` (fast beta, fast-429 probe/context-1m drop helpers),
  `providers::model::responses` (buffered and streamed commentary routing through loopback),
  and CLI `anthropic_thinking` (rejected fingerprints persisted to the session and stripped on a
  resumed process without a second 400; OAuth context-1m beta dropped and retried).
- Unit tests in `contracts::reasoning`, `config::display`,
  `providers::model::reasoning_stream`, `providers::model::bedrock` (replay
  policies, request controls, redaction retry, issue parsing),
  `providers::model::anthropic` (common betas) and `runtime::reasoning_timeout`.
- Existing suites re-run: `hermes-providers --lib`, `hermes-contracts --lib`,
  `hermes-config --lib`, `hermes-runtime --test reliability`, CLI
  `anthropic_thinking`, `import_reasoning_replay`, `thinking_only_nudge`,
  `length_continuation`, `codex_responses_policy`, `provider_request_quirks`,
  `slash_parity`, `slash_remainder`, `native_providers`, `gateway_*`,
  `interactive_chat`, TUI/RPC tests.

## Parity notes and gaps

- Rejected Anthropic thinking suppression now persists in session `model_config` and is wired on
  CLI, gateway API-server and RPC profile turns; carrying fingerprints onto compression children
  and background-review model routes is not wired yet. Canonical history is never mutated.
- Context-1m drop-after-rejection and fast-mode beta are ported for the direct Messages REST
  client; Bedrock's AnthropicBedrock header path (`context-1m` header on the SDK-style client) is
  not relevant to the direct Converse REST adapter, which sends the Converse
  `additionalModelRequestFields` controls instead.
- Fast-mode bounded `auto`/`cold` windows and other non-Anthropic tiers are unchanged; the
  unprovisioned-429 recovery stops `speed` for the lifetime of that model client (there is no
  cross-client unavailable-model set).
- Bedrock reasoning replay reconstructs reasoning ahead of text/toolUse from the
  persisted carrier; the live-only exact `bedrock_content_blocks` sidecar and
  prompt-cache `cachePoint` self-heal remain unported. Streamed Bedrock
  redacted-rejection retry (after a 200 stream exception) is not retried.
- Responses streamed reasoning creates one reasoning output item per burst; commentary/analysis
  phase message items now route to the reasoning channel rather than the final answer (the
  fallback when no interim-commentary callback is available). Gateway/CLI surfaces do not yet
  deliver `show_commentary=true` commentary as a separate interim assistant message; it displays
  on the reasoning channel gated by `display.show_reasoning`. Non-streaming encrypted reasoning
  item replay into provider inputs is unchanged (summary-only items still skip replay).
- Storage-boundary redaction is wired at the turn-loop commit boundary for
  hosts using the shared runtime policy; signed/opaque carrier bytes stay
  byte-exact. A row already persisted raw before this change is only redacted
  on the next committed turn, and rejected-thinking mirror stripping still
  happens in-memory (see above).
- Gateway `/v1/runs` and the dashboard chat stream emit `reasoning.delta` only
  when the turn's prepared `display.show_reasoning` is on; the `/api/ws` RPC
  socket continues to emit its own `reasoning.delta` frames gated by the live
  session flag.
- Thinking-timeout guidance is appended to CLI turn errors; gateway API errors
  remain intentionally generic.

## Files

Added:

- `crates/config/src/display.rs`
- `crates/providers/src/model/rejected_thinking.rs`
- `crates/contracts/src/reasoning.rs`
- `crates/providers/src/model/reasoning_stream.rs`
- `crates/runtime/src/reasoning_timeout.rs`
- `crates/cli/tests/reasoning_display.rs`
- `crates/cli/tests/bedrock_reasoning.rs`
- `crates/cli/tests/reasoning_gateway.rs`
- `crates/tui/tests/reasoning_display.rs`
- `docs/parity/REASONING_DISPLAY_PARITY.md`

Modified: `crates/contracts/src/lib.rs`, `crates/contracts/src/reasoning.rs`,
`crates/config/src/lib.rs`,
`crates/config/src/model.rs`, `crates/runtime/src/lib.rs`,
`crates/runtime/src/subagent.rs`, `crates/providers/src/model.rs`,
`crates/providers/src/model/anthropic.rs`,
`crates/providers/src/model/anthropic/{streaming,thinking}.rs`,
`crates/providers/src/model/bedrock.rs`,
`crates/providers/src/model/reasoning_replay.rs`,
`crates/providers/src/model/responses.rs`,
`crates/runtime/src/{lib,reliability/mod}.rs`,
`crates/runtime/tests/reliability.rs`,
`crates/tools/src/redact.rs`,
`crates/cli/src/{main,interactive,cron_run}.rs`,
`crates/cli/tests/anthropic_thinking.rs`,
`crates/tui/src/{app,protocol,ui}.rs`, `crates/tui/tests/reasoning_display.rs`,
`crates/rpc/src/{server,backend}.rs`, `crates/rpc/tests/gateway.rs`,
`crates/gateway/src/api_server/{mod,responses,runs,sessions}.rs`,
`crates/gateway/src/background_review.rs`,
`crates/gateway/src/api_server/dashboard/{mod,chat_runtime_tests}.rs`,
`crates/gateway/src/api_server/dashboard/assets/{dashboard.css,dashboard.js}`,
`crates/acp/src/server.rs`.

Moved/deleted: none.
