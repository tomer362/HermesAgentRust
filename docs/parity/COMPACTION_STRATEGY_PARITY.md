# Compaction strategies, handoff rules and durable manual compression

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`agent/context_compressor*.py` (`context_compressor_tail.py`, `context_compressor_prune.py`,
`context_compressor_prellm.py`, `context_compressor_handoff_drive.py`,
`context_compressor_durable.py`, `context_compressor_prompt_rules.py`,
`context_compressor_window.py`, `context_compressor_sampling.py`,
`context_compressor_typed_input.py`, `context_compressor_summary.py`),
`agent/compression_marker.py`, `agent/micro_compaction.py`, `agent/native_compaction.py`,
`agent/conversation_compression*.py`, `agent/manual_compression_feedback.py`,
`hermes_cli/partial_compress.py`, `agent/tool_dispatch_helpers.py`,
`agent/tool_executor.py`, and related tests under `tests/agent/` and `tests/gateway/`.
Current Rust seams inspected: `crates/runtime/src/{compaction*,lib.rs}`,
`crates/cli/src/{compaction,manual_compress,interactive,context_cmd,main}.rs`,
`crates/config/src/model.rs`, `crates/gateway/src/{compaction,background_review}.rs`,
`crates/rpc/src/{backend,server}.rs`, `crates/sqlite/src/lib.rs`,
`crates/tools/src/dispatcher.rs`, `crates/providers/src/model/responses.rs`.

This slice is a bounded extension over the existing default lean compaction path. Existing
stored-row/compaction replacement, summary fallback/cooldown/anti-thrash state, archives and
tool-result projection are preserved; existing callers/tests keep their behavior.

## Implemented

### Strategy selection and tail modes

New `crates/runtime/src/compaction/strategy.rs`:

- `TailMode` (`Lean` default, `Legacy`, invalid values fall back to lean), `summary_target_ratio`
  clamping (0.10..=0.80), `legacy_tail_token_budget` (`threshold * ratio`, capped at 20% of the
  window), and `resolve_model_threshold` / `model_threshold_key_rank` (`<provider>:<substr>`
  scope, longest match wins, provider scope breaks ties, lexicographic key tie-break matching
  upstream `max((rank, key))`).
- `StrategyConfig` / `StrategyRoute` / `StrategySelection` and `select_strategy`: resolves the
  lean/legacy tail mode, micro-compaction cadence/defrag settings, and native Responses gates.
- `CompactionPolicy` now carries `tail_mode`, `summary_target_ratio`, `min_tail_user_messages`,
  `model_thresholds`, `model`/`provider`, micro/native config fields, hygiene/context timeout
  settings and an optional injectable `RetryClock` (`CompactionPolicy::now()`), all defaulting
  to the previous behavior. `micro_config()` disables micro-compaction under
  `checkpoint_required`; `hygiene_settings()` and `context_timeouts(aux_timeout)` resolve the
  gateway hygiene and in-agent progress-aware timeout budgets.
- `CompressionConfig` parses `tail_mode`, `target_ratio`, `min_tail_user_messages`,
  `model_thresholds` (positive finite numeric values only), `micro_compact*`,
  `codex_responses_native*`, `checkpoint_required`, `hygiene_*` and `context_*` timeouts
  tolerantly (booleans/numeric/string truthiness and numeric strings; malformed values fall back
  to defaults, failure cooldown allows `0`). Gateway/CLI policy and RPC policy surfaces wire
  the new fields; gateway exposes `compaction::hygiene_settings`.

### Lean and legacy summary behavior

- `compaction/lean.rs`: lean augmentation appends the mechanical anchor index, the verbatim
  user-message section (24K-char budget, 4K per-message cap, typed skill turns, synthetic rows
  skipped, elision markers) and the `## Context Recovery` session_search footer exactly once.
  `append_anchor_index` is preserved as a public API; `augment_summary` is the mode-aware entry
  point (legacy returns the model text unchanged).
- Lean stale-tail demotion (`demote_stale_tail_tools`, `is_demoted_stub`): tail tool results
  older than the newest six tool rounds and at least 1,500 chars become one-line recovery stubs
  with `session_search` hints and canonical `skill_view` prune markers; planned copies are
  demoted so archive-before-stub still saves the original. Skill safety rule injection ensures
  exactly one `## Skill Safety Rule` copy rides a compacted transcript carrying `[SKILL_PRUNED:`
  markers; ghost-skill collection and marker re-injection are available for summary paths.
- In-flight user task restatement (`reappend_inflight_user_task`): an unfinished latest user
  turn (or merged in-flight carrier) is restated after the handoff when no real user follows it,
  preserving the `SUMMARY_PREFIX` latest-user contract; completed assistant answers are not
  replayed.
- Ghost-skill defense: `collect_ghosted_skill_names` collects names from existing prune markers,
  skill-scaffold user turns and lossless `skill_view` bodies, and `augment_summary` reinjects
  any marker the summarizer paraphrased away before lean/legacy augmentation.
- Legacy prompt mode: `build_summary_request` emits the flattened `[USER]/[ASSISTANT]/[TOOL]`
  serialization bounded with the existing `summary input truncated` marker in the user slot
  (no typed turns, no session log section), while lean keeps typed turns, sampling and the
  detailed session log section. `min_tail_user_messages` anchors multiple actionable user turns
  in the tail.
- Historical handoff prefix generations (`compaction/prefixes.rs`): the five byte-pinned
  upstream `_HISTORICAL_SUMMARY_PREFIXES` are recognized by `is_summary_text`,
  `handoff::starts_with_summary_prefix` and `_strip_summary_prefix` (before the bare handoff
  marker so old rows are stripped to their bodies instead of leaving residual boilerplate).
- Summary provenance validation (`validate_summary_user_provenance`) rejects invented
  `User asked:` attribution when the window has no user-authored turn; runtime and manual
  compression route the error through the normal summary-failure path.
- Anti-growth salvage: when the optional lean appendix would grow the transcript or leave the
  compacted view above the trigger, runtime/manual commits retry with only the optional
  verbatim/recovery appendix removed (anchors and model text stay). This preserves the existing
  would-grow refusal, strike, and auto-compaction tests while using full lean sections whenever
  they fit.

### Micro-compaction strategy

New `crates/runtime/src/compaction/micro.rs`: rolling per-exchange state machine
(`MicroCompaction`, `MicroConfig`, `MicroRequest`, `MicroOutcome`) with:

- one exchange absorption per pass (assistant + tool rows up to a user boundary; user turns never
  absorbed), assistant-role rolling marker carrying the micro metadata tag in `reasoning` (wire
  invisible), cursor derived from the spliced list, resume rehydration from the surviving marker;
- cadence (`micro_compact_every_n_turns`, clamped >= 1), defrag threshold overwrite, bounded
  consecutive-failure skip (3 strikes at the same cursor), cooldown-free failure outcomes;
- upstream micro summary prompt (language rule + latest typed user reference), redaction of
  exchange content, adjacent plain user turn merging, and `find_one_exchange`/`splice` helpers;
- the native runtime turn loop now invokes `MicroCompaction::pass_async` after a committed final
  assistant turn (upstream `finalize_turn` hook): off by default, skipped under
  `checkpoint_required`, saves the rewritten view as a compaction replacing the stored rows when
  the rewrite shrinks the transcript, and never fails the committed turn on a micro error.
  Cadence and consecutive-failure state persist in `CompactionGuard`
  (`micro_turns_since_pass`, `micro_consecutive_failures`, `micro_last_failure_cursor`) and are
  reset at full-compaction boundaries; the cursor/rolling summary still rehydrate from the
  surviving marker row.
- deterministic fake-model tests covering absorption, cadence, failure skip, defrag, rehydration,
  marker contracts, language reference and user verbatim preservation.

### Native Responses compaction

New `crates/runtime/src/compaction/native.rs`: upstream `native_compaction.py` helpers —
narrow model eligibility (`gpt-5.6` family, Astra on official Codex OAuth), direct OpenAI/Codex
route gate, capability resolution, automatic/explicit threshold resolution with 8,192 safety
margin and 1,024 floor, `native_compaction_context_management`, rejection classification
(400/unknown + field + rejection wording), checkpoint detection and interim reasoning merge,
and `prune_pre_checkpoint_items` (newest checkpoint run, plaintext user retention with typed
`input_text` truncation/image-only retention/mixed-boundary fail-closed, whole summary
retention with dedupe and source-based detection, 64K/32K token budgets).

Provider integration (`Responses`): `with_native_compaction` attaches the opt-in flag,
threshold, local trigger and checkpoint gate; `attempt` sends `context_management` only when
all gates pass, replays persisted compaction checkpoints only when the request is eligible,
prunes pre-checkpoint input, and `complete` disables native compaction after one structured
rejection retry. `ChatModel::with_native_compaction` is wired through the
`auxiliary::apply_for_native*` helpers; the CLI initial build and interactive `/model` switch
(after `apply_for_native_with_headers`) and the gateway/RPC turn preparation
(`apply_for_native_with_headers_and_trigger`) pass the live local trigger threshold to it.

### Request estimates, hygiene timeouts, streamed summaries and host seams

- `compaction/estimate.rs`: `estimate_tools_tokens` and `estimate_request_tokens`
  (`_estimate_tools_tokens_rough` / `estimate_request_tokens_rough`: system prompt + messages +
  tool schema name/description/compact-parameters cost), plus
  `CompactionPolicy::estimate_request_tokens` / `should_compact_with_request` and
  `reliability::context::context_budget_with_request`. CLI interactive `/context` and `/compress`
  estimates, RPC `session.stats` budgets and RPC `session.compress` before/after estimates include
  system-prompt and tool-schema overhead; the runtime turn-loop trigger keeps the transcript
  estimate with the provider real-prompt floor (pre-existing tests preserve that floor).
- `compaction/hygiene.rs`: selected-profile hygiene settings
  (`HygieneSettings::from_policy`), pre-agent planning (`plan_hygiene`: actual > anchored >
  estimated token source, hard message limit, cooldown/in-flight gates), cooldown ladder
  (`1x/3x/9x`, capped 3600s, zero base stays zero, persisted `HygieneFailureState`), progress-aware
  wait state machine (`HygieneFence::wait_outcome` and `next_slice`: extend / turn-hold /
  idle-timeout / total-ceiling / fence-cancelled, deadline extension for prompt reading),
  `wait_should_extend`, `hygiene_compaction_recovered`/`compression_made_progress`, timeout copy,
  `bound_model_input_without_hygiene`, and `resolve_context_timeouts` for the in-agent
  `compression.context_*` budgets.
- Responses summaries: `Responses::summary_body` applies task reasoning controls
  (`summary_fields_for_provider`: task `extra_body.reasoning` over model reasoning config,
  falsy effort -> `medium`, disabled -> `effort: none` where supported, chat-era OpenAI models
  omit the field, encrypted-reasoning include only when enabled), sets the content-addressed
  `prompt_cache_key` from the session cache scope (unless xAI/opted out/extra-body override) and
  default prompt-cache retention; `Responses::summarize` aggregates streamed SSE summaries
  (`response.output_text.delta` / `output_item.done` + `response.completed`, typed
  truncation/refusal/empty failures and usage) for Codex routes and via
  `with_streamed_summary(true)`; Chat Completions summaries apply the auxiliary request policy
  for task reasoning controls. Auxiliary route resolution propagates the session cache scope to
  summary candidates.
- Background review: the detached in-memory fork session carries local compaction/guard state
  and runs the profile compaction policy (archive writes disabled), bounding oversized review
  snapshots without touching the parent session or its durable compaction state.

### Durable handoff, prune and pre-LLM integration

- `compaction/handoff.rs`: handoff classification (`Standalone`/`Merged`, paraphrased marker
  vocabulary fallback), actionable-user filtering (`is_real_user_turn`, synthetic prefixes,
  continuation markers), and `reference_handoff_would_drive_next_model_call` (sole-handoff
  guard including merged completed assistant carriers, trailing tools, embedded live asks and
  real follow-up users). Window/user-provenance/language reference logic now uses actionable
  user turns and typed user text.
- `compaction/prune.rs`: Pass 4 protected-tail pressure demotion with soft ceiling, recent floor,
  spared pending round and unread head/tail excerpt stubs (`unread_excerpt_stub`, JSON envelope
  unwrapping, 1,200-char excerpt bounds); integrated after existing prune passes in
  `prune_old_tool_results`.
- Durable guard: `CompactionGuard::clear_for_manual` mirrors `compress(force=True)` cleanup
  (cooldown/error/timeout/truncation/structural backoff; strikes preserved). SQLite
  `save_compaction_guard` also mirrors cooldown, error, fallback streak, ineffective count,
  recovery deadline and overload streak onto `session_metadata` columns in the same transaction.
- `CompactionPolicy::now()` lets tests/hosts supply `ManualClock`; runtime compaction guard
  transitions use the policy clock.

### Compression markers and dispatch guard

New `crates/runtime/src/compaction/marker.rs` replaces the inline marker helpers with the
upstream `compression_marker.py` behavior: `⟪HERMES-CONTEXT-COMPRESSION: ...⟫` elision markers
with comma counts, `elide`/`elide_middle`, max marker width, and artifact matcher (prefix + first
rendered numeric count; bare prefix/template/legacy `...[truncated]` never match).
`compression_artifact_argument_paths` walks nested args. `Tools::prepare` and
`Tools::invoke_internal` reject effect-capable calls with artifacts (read-only tools may quote
them), returning the upstream `suspected_pruned_tool_arguments` JSON payload with message and
`argument_paths`; the runtime preserves that structured block payload.

### Tool stubs, images and archive cleanup

Existing specialized/generic tool-result stub coverage is preserved; new regression tests cover
spared-image keep-newest accounting (spared images still consume the window), multimodal
envelope default/truthy summary handling, archive discard idempotence, and the existing
archive-before-stub/revert/readback paths. `is_summary_stub` now also recognizes lean demoted
stubs so re-prune passes do not rewrite them.

### CLI manual `/compress`

`crates/cli/src/manual_compress.rs` now hosts the shared prepare/apply core used by interactive
chat:

- `prepare_manual`: preview (no model call, history untouched), `here [N]` split + whole-window
  fallback, focus topic override, session-aware window planning, summary request build.
- `finalize_manual`: `force=True` guard cleanup, provenance validation, grounding, mode-aware
  lean augmentation, main-model retry access verdict handoff, failure abort/fallback selection
  through the durable guard at an injected `now`, anti-growth salvage, would-grow refusal with
  archive cleanup and rejected strike, partial head/tail rejoin, and success/refusal/fallback
  feedback.
- `summarize_manual_compression` mirrors upstream feedback wording (headline, token line,
  optional note), force-redacts failure reasons at the UI boundary, reports dropped counts,
  explains fewer-messages-can-raise-estimate, and keeps unchanged token line on no-op/refusal.
- Interactive `/compress` now loads/saves the durable guard, records success/failure/refusal,
  uses the policy clock, and preserves existing output lines/icons.
- Tests use a fake model (`FakeModel` closure/struct) and `ManualClock` for preview/apply,
  fallback cooldown arming, terminal abort, refusal strike/archive discard, partial tail, and
  denser-summary feedback; an interactive fixture integration test exercises preview then apply,
  persisted compaction rows, unchanged stored transcript and guard state.

## Tests

Added/updated deterministic tests:

- Runtime unit tests in `compaction::{strategy,native,micro,handoff,lean,marker,prune,guard,
  media,archive,summarize,estimate,hygiene}` and `compaction.rs` (`pruning_tests`), plus
  `runtime/tests/compaction.rs` preserved unchanged and new
  `runtime/tests/compaction_remainder.rs` (post-turn micro compaction, durable cadence/failure
  state, checkpoint skip, request overhead, >160K lean sampling and legacy truncation).
- CLI unit tests in `crates/cli/src/manual_compress.rs` (fake model + injected clock), interactive
  fixture test in `crates/cli/tests/compaction.rs`; existing `slash_remainder` and
  `gateway_compaction` suites re-run.
- Config tests in `crates/config/src/model.rs` (hygiene/context timeout parsing); gateway
  compaction policy/hygiene settings tests in `crates/gateway/src/compaction.rs`; background
  review detached compaction test in `crates/gateway/src/background_review.rs`; SQLite guard
  mirror test in `crates/sqlite/tests/compaction_guard.rs`; provider summary reasoning, cache-key,
  streamed SSE and native payload/prune tests in `crates/providers/src/model/responses.rs`;
  dispatcher marker guard test in `crates/tools/src/dispatcher.rs`.

Commands run with `CARGO_INCREMENTAL=0`, shared
`CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target`, and a source-file touch
before each invocation:

- `cargo test -p hermes-runtime --lib` (unit suites including all new tests)
- `cargo test -p hermes-runtime --test compaction --test reliability --test compaction_remainder`
- `cargo test -p hermes-config --lib`
- `cargo test -p hermes-gateway --lib compaction::` / `background_review::`
- `cargo test -p hermes-sqlite --test compaction_guard`
- `cargo test -p hermes-providers --lib` (including `summary_body`, `streamed_summary`,
  `native_compaction_payload`)
- `cargo test -p hermes-tools --lib compression_marker_artifacts`
- `cargo test -p hermes-cli --bin hermes manual_compress`
- `cargo test -p hermes-cli --test compaction --test slash_remainder --test gateway_compaction`
- `cargo clippy -p hermes-runtime -p hermes-config -p hermes-cli -p hermes-gateway -p hermes-rpc
  -p hermes-tools -p hermes-providers -p hermes-sqlite --all-targets -- -D warnings`

No wall-clock sleeps were added; timeout/cooldown tests use explicit `now`/`ManualClock`.

## Parity notes and gaps

- Micro-compaction is now invoked post-turn by the native runtime loop with guard-persisted
  cadence/failure state; hosts that construct their own loops can still drive
  `MicroCompaction::pass`/`pass_async`. Defrag and per-exchange cursor rehydration remain the
  runtime behavior; a stopped session's cadence counter is stored in the durable guard row.
- Native Responses compaction local-trigger clamping is wired on the CLI initial model,
  interactive `/model` switch, gateway/RPC preparation
  (`apply_for_native_with_headers_and_trigger`) and background review/aux routes.
  Pre-checkpoint pruning uses item-only detection in the provider
  (no parallel `item_sources` mapping from raw chat rows); the helper accepts sources and is
  tested with them directly.
- Legacy prompt mode still shares the current typed sampling helpers' redaction/serialization
  behavior; historical handoff prefixes are recognized/stripped, but legacy summary requests do
  not port upstream's old prompt templates beyond the existing flattened prompt.
- Hygiene planning/timeouts/cooldown/recovery/payload bounding live in the shared runtime module
  and profile config, and gateway exposes resolved settings; the gateway API server does not yet
  run a detached hygiene turn-hold/fence worker around its turns (the pre-agent gateway session
  hygiene loop remains a host-level follow-up).
- Request-size overhead is used by CLI interactive `/context` + manual `/compress`, RPC
  `session.stats` + `session.compress`, and exposed via policy/context APIs; the runtime automatic
  turn-loop trigger still compares the transcript estimate (floored by provider prompt usage)
  so existing low-window fixtures keep their trigger timing.
- Streamed Responses summaries are default-on for Codex/auxiliary Codex routes and opt-in via
  `with_streamed_summary`; generic loopback/relay summary requests stay buffered unless opted in.
  Summary reasoning controls apply to Responses and Chat Completions; Anthropic summary calls
  still carry no thinking, as recorded upstream.
- Memory-provider summary context (`_memory_provider_section` / `memory_context`) is not threaded
  through the runtime summary policy/request yet; the existing memory snapshot blocks remain in
  the system prompt, not the summarizer source material.
- Micro marker metadata is stored in the assistant `reasoning` vector with a private item type
  (the transcript contract has no metadata map); wire adapters ignore unknown reasoning types.
- Pressure-tail demotion and unread excerpts are exercised with deterministic unit tests, not
  the pinned Python comparison corpus; proactive prune (`prune_tool_results_only`) and cold-cache
  rearm hysteresis remain outside this slice.
- Archive retention/reference-sweep cleanup in `tools/results.py` remains unported; this slice
  covers discard-on-rejection, failed-write revert, readback pointer reuse and archive-list
  de-duplication.
- CLI manual compression does not implement a compression lock/lease (`lock_skipped` wording),
  the Codex app-server native path, or cross-surface gateway/ACP `compress_now` dispatch; it
  shares the parser/preview/apply core with the CLI interactive surface.
- Config `compression.max_attempts`, proactive prune keys, idle compaction and prepare-ahead
  remain unparsed/not wired here (schema defaults already list them).
- No `PORT_SPEC` files were edited.

## Files

Added:

- `crates/runtime/src/compaction/handoff.rs`
- `crates/runtime/src/compaction/lean.rs`
- `crates/runtime/src/compaction/marker.rs`
- `crates/runtime/src/compaction/micro.rs`
- `crates/runtime/src/compaction/native.rs`
- `crates/runtime/src/compaction/prune.rs`
- `crates/runtime/src/compaction/strategy.rs`
- `crates/runtime/src/compaction/estimate.rs`
- `crates/runtime/src/compaction/hygiene.rs`
- `crates/runtime/src/compaction/prefixes.rs`
- `crates/runtime/tests/compaction_remainder.rs`
- `docs/parity/COMPACTION_STRATEGY_PARITY.md`

Modified:

- `crates/runtime/src/compaction.rs`
- `crates/runtime/src/compaction/{archive,guard,handoff,media,micro,scaffold,summarize}.rs`
- `crates/runtime/src/lib.rs`
- `crates/runtime/src/reliability/context.rs`
- `crates/config/src/model.rs`
- `crates/gateway/src/{api_server/mod,background_review,compaction}.rs`
- `crates/rpc/src/{backend,server}.rs`
- `crates/providers/src/{auxiliary,model,model/responses,model/responses/reasoning}.rs`
- `crates/tools/src/dispatcher.rs`
- `crates/sqlite/src/lib.rs`
- `crates/sqlite/tests/compaction_guard.rs`
- `crates/cli/src/{compaction,interactive,main,manual_compress}.rs`
- `crates/cli/tests/compaction.rs`
- `docs/parity/AGENT_RELIABILITY_PARITY.md`

Moved/deleted: none.
