# Agent response reliability ladders and context safety

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/turn_truncation.py`, `agent/repetition_guard.py`, `agent/turn_empty_response.py`,
`agent/empty_response_guard.py`, `agent/turn_retry_state.py`, `agent/turn_loop_errors.py`,
`agent/retry_utils.py`, `agent/context_breakdown.py`, `agent/context_compressor*.py`,
`agent/bounded_response.py`, `session_rules/turns.py`, plus their tests in
`tests/agent/` (`test_repetition_guard.py`, `test_empty_response_guard.py`,
`test_continuation_repetition_guard.py`, `test_context_breakdown.py`,
`test_empty_retry_machinery_budget.py`, `test_infinite_compaction_loop.py`,
`test_truncated_tool_call_boost.py`). Current Rust seams inspected: `crates/runtime/src`
(turn loop, compaction, prompts, token budgeting), `crates/tools/src/dispatcher.rs`,
`crates/cli/src/{interactive,context_cmd}.rs`, `crates/gateway/src/background_review.rs`,
`crates/rpc/src/{server,backend}.rs`.

This slice is a bounded extension of the existing provider-owned truncation/nudge recovery.
Existing turn behavior, durable transcript shape, and tool approval/effect semantics are
preserved.

## Implemented

### Shared runtime reliability module

New module `crates/runtime/src/reliability/`:

- **Repetition guard** (`repetition.rs`): the upstream conservative detector and
  `RunawayStreamWatch` now live in the runtime and are shared by the provider adapters
  (`crates/providers/src/model/repetition.rs` is a thin re-export shim) and the native turn
  loop. Detection stays fail-open below 400 chars, requires 60-char exact windows covering at
  least half the text, and only discards a completed answer at the 16k-char runaway scale.
  The runtime checks completed buffered replies and preserves the existing provider stream-cut
  notices.
- **Truncation / max-token ladder** (`truncation.rs`, `prompts.rs`): shared bounded
  `TruncationLadder` (4 text continuations, 4 truncated-tool-call retries, boosted
  `max_tokens` arithmetic capped by the model output limit, thinking-budget exhaustion and
  repetition-dominated abort, prompt-filled-window headroom check, stitched partial ceiling).
  `ModelReply::Truncated` (`crates/contracts`) is the explicit runtime signal for adapters or
  scripted models; existing provider adapters keep their wire-specific finish-reason parsing
  and reuse the same shared nudges/boost arithmetic/think-block stripping. A truncated tool call
  is never persisted as an intent and never reaches preparation/approval/execution.
- **Empty-response ladder** (`empty.rs`): deterministic-empty guard (two same-signature
  empty attempts with zero-output usage or no observed generation), cost-aware retry budget
  (3 -> 1 when one attempt's estimated input cost reaches the threshold, default $0.25),
  request-only post-tool and thinking-only nudges, bounded exponential backoff, and injectable
  `RetryClock` (`SystemClock` for production, `ManualClock` records waits without sleeping).
  Blank/thinking-only replies are never stored as durable rows; exhausted ladders return the
  existing `TurnError::Empty` so gateway failure mapping is unchanged.
- **Context breakdown and budget** (`context.rs`): category breakdown with the eight upstream
  categories (conversation always present; optional zero categories omitted), 5x20 glyph grid,
  category table/summary renderers, provider-usage precedence with estimate clamping, and
  `ContextBudget` (window, output reservation, compaction threshold, free space, remaining
  until compaction, continuation headroom). `pressure_with_real_floor` mirrors upstream's
  provider-prompt floor.
- **Policy and entry points** (`mod.rs`): `ReliabilityPolicy` with `upstream()` defaults and
  `legacy()` compatibility; `run_turn_with_policy` / `run_turn_steered_with_policy` accept a
  policy, while existing `run_turn` / `run_turn_steered` keep `legacy()` behavior (provider
  ladders unchanged, no new runtime empty retries). `Model::set_max_output_tokens` is a
  default-no-op hook used by the truncation tool-call retry ladder.

### Turn-loop and compaction integration

`crates/runtime/src/lib.rs` now:

- Tracks the provider-reported prompt size across iterations and feeds it to the compaction
  trigger through `CompactionPolicy::should_compact_with_prompt` (`crates/runtime/src/compaction.rs`),
  flooring the rough estimate with real provider pressure (bounded once per turn as before).
- Request-size estimates (`compaction::estimate_request_tokens` / `context_budget_with_request`)
  add system-prompt and tool-schema overhead for host budget surfaces, and the same turn loop
  now invokes post-turn micro-compaction (`MicroCompaction::pass_async`) with guard-persisted
  cadence/failure state when `compression.micro_compact` is enabled; compaction hygiene timeout
  state lives in `compaction::hygiene` with injectable explicit clock values (no sleeps).
- Collapses request-only continuation trails/hints without mutating the stored transcript;
  commits only the final assistant answer (or the safety notice when a ladder ends).
- Keeps existing tool preparation/approval/execution order; only validated `ModelReply::ToolCalls`
  batches reach `prepare_tools` / `execute_tools`.

### Remaining-host policy entry points and reasoning storage redaction

- CLI `run_one_turn` (chat/one-shot/interactive turns), CLI cron runs, gateway API-server
  buffered/streamed/session chat/Responses/`/v1/runs`, and gateway background review now call
  `run_turn_with_policy` / `run_turn_steered_with_policy` with `ReliabilityPolicy::legacy()`
  plus the profile's storage-boundary reasoning redactor
  (`hermes_tools::redact::reasoning_redactor_for_profile`, gated by `security.redact_secrets`).
  The RPC profile backend attaches the same redactor to its configured policy. Ladder behavior
  on those hosts is otherwise unchanged (legacy compatibility), so only opt-in RPC turns schedule
  runtime empty retries. Unsigned reasoning mirrors are redacted before commit; signed/opaque
  replay blobs stay byte-exact.

### CLI `/context all` skill-file IO and context-file lines

- `hermes_tools::skills_list::skill_md_sizes(profile_root)` exposes the scanned skill map
  (frontmatter and directory names -> `SKILL.md` byte size, local precedence first) with metadata
  stat only; CLI `/context all` now attributes `SKILL.md` tokens from this map instead of calling
  `SkillsTool::view` and parsing its JSON.
- Interactive `/context [all]` computes the session's context-file manifest through the shared
  runtime `list_context_file_sources` (workspace cwd + profile root) and appends
  `render_context_file_lines` output after the breakdown/tables/hint lines.

### CLI, RPC and config wiring

- `crates/cli/src/context_cmd.rs` now computes categories/grid/table/summary through the shared
  runtime context module while keeping the CLI `/context [all]` detail rows and output shape;
  expanded skill rows use the scanned skill-file byte map and `/context` renders context-file
  status lines when the workspace/profile has instruction files.
  Interactive `/context` also projects the live prompt-cache host window through the shared
  `render_prompt_cache_line` renderer when a cache window is known.
- `crates/rpc/src/server.rs` `session.stats` now reports `context_used`, `context_percent`,
  `context_estimated`, `context_breakdown` and `context_budget` derived from live/stored
  transcript and model/compression config; existing required fields remain present.
- `crates/rpc/src/backend.rs` builds a `ReliabilityPolicy` from the profile's
  `agent.empty_response_guard` settings and runs turns through `run_turn_steered_with_policy`.
- `crates/config/src/model.rs` parses `agent.empty_response_guard` tolerantly (string booleans,
  numeric strings, malformed values fall back to upstream defaults).
- `crates/gateway/src/background_review.rs` and `crates/tools/src/dispatcher.rs` were inspected;
  the review path keeps its existing bounded digest/limits and the tool dispatcher's approval
  and effect policy is unchanged.

## Tests

- `crates/runtime/tests/reliability.rs` (fake `Model`, in-memory `Session`, record-only
  `ToolDispatcher`, `ManualClock`; no wall-clock sleeps): injected reasoning redactor masks
  unsigned mirrors and preserves signed/encrypted carrier bytes, verbatim without a redactor;
  repetition stop-path discard vs
  asked-for repeat delivery, text continuation stitching and durable-row cleanliness, fourth
  truncation ceiling, thinking/repetition truncation abort, prompt-filled-window stop,
  truncated tool-call cap boosts and non-execution, retry-then-valid-call execution, empty
  retry/backoff/recovery, deterministic-empty short-circuit, cost-reduced budget, bounded
  retry exhaustion, legacy entry-point behavior, thinking-only nudges, post-tool nudge,
  provider-pressure compaction trigger and low-pressure no-op, disabled truncation/empty
  policies.
- Unit tests in `reliability::{repetition,truncation,empty,context}` cover detector shapes,
  boost arithmetic, ladder orders/ceilings, zero-output/signature/cost logic, backoff bounds,
  request-hint immutability, breakdown categories, grid math, budget/pressure floor.
- Existing suites re-run: `hermes-runtime` (unit + all integration tests), `hermes-config`,
  `hermes-providers --lib`, CLI `interactive_chat`, `slash_remainder`,
  `length_continuation`, `thinking_only_nudge`, RPC `method_coverage`, plus clippy
  `-D warnings` on affected crates.

## Parity notes and gaps

- Provider adapters (`ChatModel` variants) still own their wire-level `finish_reason`
  parsing and their existing internal `Recovery` path; `ModelReply::Truncated` and the runtime
  ladder are available to generic/scripted models and future adapters, with shared helpers so
  copy and arithmetic cannot drift. Moving every adapter to return `Truncated` instead of
  resolving recovery internally is deliberately not done in this slice.
- CLI/Gateway/background-review hosts now enter the shared policy entry points with
  `ReliabilityPolicy::legacy()` defaults plus the profile reasoning redactor; only the RPC profile
  backend opts into runtime empty-retry configuration. Moving those hosts to full upstream
  ladders (enabled empty retries/truncation policies) remains a follow-up. Background review
  carries detached in-memory compaction state/policy without changing its turn-loop reliability
  policy.
- The empty-retry fallback-provider chain and `(empty)` sentinel commit from upstream are not
  ported; the runtime still returns `TurnError::Empty` after the bounded ladder, matching the
  gateway's existing `empty_response_exhausted` mapping.
- Deterministic-empty cost estimation uses the bundled pricing snapshot via the model's
  `billing_route`; unknown pricing fails open to the default budget.
- CLI `/context` renders the provider-cache clock line from the live prompt-cache host window;
  `/context all` uses the scanned profile skill map (project-scoped skill paths require a project
  cwd seam and are not included in that map yet). RPC stats use local estimates because provider
  prompt anchors are not persisted per session; RPC `session.stats` already reports
  `context_files`/`prompt_cache`, and CLI `/context` now prints the same context-file lines.
- `/context` and `/usage` CLI output shape is preserved; no new root-level files or
  `PORT_SPEC` edits.

## Files

Added:

- `crates/runtime/src/reliability/mod.rs`
- `crates/runtime/src/reliability/repetition.rs`
- `crates/runtime/src/reliability/truncation.rs`
- `crates/runtime/src/reliability/empty.rs`
- `crates/runtime/src/reliability/context.rs`
- `crates/runtime/src/reliability/prompts.rs`
- `crates/runtime/tests/reliability.rs`
- `docs/parity/AGENT_RELIABILITY_PARITY.md`

Modified: `crates/contracts/src/{lib,reasoning}.rs`, `crates/runtime/src/lib.rs`,
`crates/runtime/src/reliability/mod.rs`, `crates/runtime/tests/reliability.rs`,
`crates/runtime/src/compaction.rs`,
`crates/providers/src/model/{repetition,truncation,responses}.rs`,
`crates/config/src/model.rs`, `crates/tools/src/redact.rs`, `crates/tools/src/skills_list.rs`,
`crates/cli/src/{context_cmd,interactive,main,cron_run}.rs`,
`crates/gateway/src/background_review.rs`,
`crates/gateway/src/api_server/{mod,responses,runs,sessions}.rs`,
`crates/rpc/src/{server,backend}.rs`.

Moved/deleted: none at repository level (the provider repetition implementation moved into the
runtime module; the provider file remains as a referenced re-export shim).

## Depth 2 extension

See `AGENT_CORE_REMAINDER_DEPTH2_PARITY.md` for coding-context, context-file manifest and RPC context-breakdown/tool-pin/prompt-cache projections.
