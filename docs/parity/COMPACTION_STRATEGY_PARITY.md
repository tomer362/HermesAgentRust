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
  `model_thresholds`, `model`/`provider`, micro/native config fields, and an optional injectable
  `RetryClock` (`CompactionPolicy::now()`), all defaulting to the previous behavior.
- `CompressionConfig` parses `tail_mode`, `target_ratio`, `min_tail_user_messages`,
  `model_thresholds` (positive finite numeric values only), `micro_compact*`,
  `codex_responses_native*`, and `checkpoint_required` tolerantly (booleans/numeric/string
  truthiness; malformed values fall back to defaults). Gateway/CLI policy and RPC policy
  surfaces wire the new fields.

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
rejection retry. `ChatModel::with_native_compaction` is wired through
`auxiliary::apply_for_native`, and the CLI initial build and interactive `/model` switch pass
the live local trigger threshold.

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
  media,archive,summarize}` and `compaction.rs` (`pruning_tests`), plus `runtime/tests/compaction.rs`
  preserved unchanged.
- CLI unit tests in `crates/cli/src/manual_compress.rs` (fake model + injected clock), interactive
  fixture test in `crates/cli/tests/compaction.rs`; existing `slash_remainder` and
  `gateway_compaction` suites re-run.
- Config tests in `crates/config/src/model.rs`; SQLite guard mirror test in
  `crates/sqlite/tests/compaction_guard.rs`; provider native payload/prune test in
  `crates/providers/src/model/responses.rs`; dispatcher marker guard test in
  `crates/tools/src/dispatcher.rs`.

Commands run with `CARGO_INCREMENTAL=0`, shared
`CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target`, and a source-file touch
before each invocation:

- `cargo test -p hermes-runtime --lib` (unit suites including all new tests)
- `cargo test -p hermes-runtime --test compaction --test reliability`
- `cargo test -p hermes-config --lib`
- `cargo test -p hermes-sqlite --test compaction_guard`
- `cargo test -p hermes-providers --lib native_compaction_payload` (and full providers lib check)
- `cargo test -p hermes-tools --lib compression_marker_artifacts`
- `cargo test -p hermes-cli --bin hermes manual_compress`
- `cargo test -p hermes-cli --test compaction --test slash_remainder --test gateway_compaction`
- `cargo clippy -p hermes-runtime -p hermes-config -p hermes-cli -p hermes-gateway -p hermes-rpc
  -p hermes-tools -p hermes-providers -p hermes-sqlite --all-targets -- -D warnings`

No wall-clock sleeps were added; timeout/cooldown tests use explicit `now`/`ManualClock`.

## Parity notes and gaps

- Micro-compaction is implemented as a runtime strategy state machine with an injectable
  summarizer and config/strategy selection, but the default runtime turn loop does not invoke it
  automatically after each turn (upstream `finalize_turn` hook has no direct counterpart yet).
  Hosts/tests can drive `MicroCompaction::pass`; persistent cadence/failure state across process
  restarts is not stored in the guard row yet.
- Native Responses compaction local-trigger clamping is wired on the CLI initial model and
  interactive model switch; gateway/RPC model construction calls `auxiliary::apply_for_native`
  which passes no local trigger (automatic mode falls back to upstream's 200K default there
  until the caller re-applies `ChatModel::with_native_compaction`). Pre-checkpoint pruning uses
  item-only detection in the provider (no parallel `item_sources` mapping from raw chat rows);
  the helper accepts sources and is tested with them directly.
- Legacy prompt mode still shares the current typed sampling helpers' redaction/serialization
  behavior and does not port upstream's `_HISTORICAL_SUMMARY_PREFIXES` byte-pinned old prefixes.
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
- `docs/parity/COMPACTION_STRATEGY_PARITY.md`

Modified:

- `crates/runtime/src/compaction.rs`
- `crates/runtime/src/compaction/{archive,guard,media,scaffold,summarize}.rs`
- `crates/runtime/src/lib.rs`
- `crates/config/src/model.rs`
- `crates/gateway/src/compaction.rs`
- `crates/rpc/src/{backend,server}.rs`
- `crates/providers/src/{auxiliary,model,model/responses}.rs`
- `crates/tools/src/dispatcher.rs`
- `crates/sqlite/src/lib.rs`
- `crates/sqlite/tests/compaction_guard.rs`
- `crates/cli/src/{compaction,interactive,main,manual_compress}.rs`
- `crates/cli/tests/compaction.rs`

Moved/deleted: none.
