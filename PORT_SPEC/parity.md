# Parity ledger

Track implementation order and merges in [the port checklist](TODO.md).
Status begins at planned. Use implemented for locally verified Rust behavior and
verified for merged behavior with parity evidence. Split each group into
individual feature rows as its contracts are inventoried. Attach the exact
upstream revision, fixture or test invocation, compared outputs, and merged PR
for every verified row.

> **Supersession note (reconciled at `6acfe13`, refreshed at `5b80529` and `e79e830`):**
> sections are kept in merge order. Where an earlier section records a gap that
> a later merged feature closed, the "Reconciliation through `dev/port` at
> `e79e830` (#385)" section at the end (and its `5b80529` (#352) predecessor) plus
> [TODO.md](TODO.md)/[inventory.md](inventory.md) are authoritative. Older notes are
> retained for historical evidence and PR attribution.

| Capability | Upstream reference | Acceptance evidence | Status |
| --- | --- | --- | --- |
| CLI turn, streaming, tool result, resume | `run_agent.py`, `agent/conversation_loop.py`, `hermes_cli/main.py` | Differential comparison below, CLI event and failure tests, local contention test | Verified for the scripted slice in [PR #1](https://github.com/tomer362/HermesAgentRust/pull/1) |
| Session identity | `session_rules/session_ids.py` | Upstream interactive ID recognizer, exact spelling on SQLite round-trip, collision refusal, lock path isolation | Verified for the fixture CLI in [PR #2](https://github.com/tomer362/HermesAgentRust/pull/2) |
| Named profile selection and state isolation | `hermes_cli/main.py`, `hermes_cli/profiles.py` | Five differential selection cases, separate SQLite histories, linked-state denial | Fixture CLI evidence in [PR #3](https://github.com/tomer362/HermesAgentRust/pull/3) |
| Config, profiles, authentication, import, session lifecycle | `hermes_cli/`, `hermes_state.py`, `persistence/` | Precedence, profile isolation, ID preservation, rollback, restart | Verified one-session text import |
| OpenAI-compatible text turns | `agent/chat_completion_nonstream.py`, `agent/turn_response_intake.py` | Loopback HTTP request and resume compared to Python | Scoped adapter |
| Responses encrypted reasoning replay | `agent/codex_responses_adapter.py` (`_capture_encrypted_item`, `_replay_reasoning_items`, `_preflight_encrypted`) and `agent/transports/codex.py` (`_reasoning_fields` include) at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::buffered_responses_replays_encrypted_reasoning_across_resume`, `provider::streamed_responses_replays_encrypted_reasoning_across_resume`; `tests/compare_codex_responses.py` and `compare_codex_responses_stream.py` compare replayed input and `include` across a resumed session; Responses request-policy tests in `model/responses.rs`, `cli/tests/codex_responses_policy.rs` | Implemented; generic route plus Codex-backend/issuer provenance, compaction items and message-item id replay (#210); remaining request-policy caveats recorded below |
| Responses reasoning controls | `agent/transports/codex.py` (`_resolve_reasoning`, `_reasoning_fields`), `agent/reasoning_effort.py` (`clamp_effort`, `codex_supported_efforts`), `hermes_constants.py` (`parse_reasoning_effort`, `resolve_reasoning_config`), `agent/turn_empty_response.py` (thinking-only retry hint) and `agent/codex_responses_adapter.py` (`_ReplayItem` ordering) at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::responses_reasoning_fields_follow_profile_effort`, `provider::{buffered,streamed}_responses_keeps_reasoning_only_turns`, `provider::responses_reasoning_only_turns_fail_after_nudges_are_exhausted`, `provider::{buffered,streamed}_responses_replays_reasoning_after_call_by_output_index`; `tests/compare_codex_responses.py` (`--reasoning-effort`, `--scenario order`, `--scenario thinking-only`) and `compare_codex_responses_stream.py --reasoning-effort`; `cli/tests/provider_request_quirks.rs`, `model/responses.rs` route/reasoning tests | Implemented including profile-declared vocabularies, `reasoning.context`, xAI/profile-reasoning routes and the Codex backend (#210/#231); remaining provider policy caveats below |
| Anthropic extended thinking | `agent/anthropic_adapter.py` (`_thinking_kwargs`, `_supports_adaptive_thinking`, `_supports_xhigh_effort`, `_accepts_thinking_disable`, `_is_pre_thinking_haiku`, `THINKING_BUDGET`, `ADAPTIVE_EFFORT_MAP`), `agent/transports/anthropic.py` (`normalize_response`), `agent/anthropic_message_convert.py` (`_sanitize_replay_block`, `_replay_ordered_blocks`, `assistant_replay_carrier`) and `agent/chat_completion_helpers.py` (`_call_anthropic` thinking watch) at `403e21026342e4fb5856fee10926213e10b9e678` | `anthropic_thinking::{request_thinking_fields_follow_profile_effort_and_model,buffered_thinking_replays_in_order_across_the_tool_loop_and_resume,streamed_thinking_replays_in_order_across_the_tool_loop_and_resume,thinking_before_text_is_not_visible_output,live_thinking_loop_is_cut}` and `model::anthropic::thinking` unit tests | Loopback only. Gaps: reasoning display, only the interleaved-thinking beta is sent, rejected-signature recovery, summary calls carry no thinking |
| Buffered generic Responses turns | `agent/transports/codex.py`, `agent/codex_responses_adapter.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::codex_responses_preserves_preamble_and_replays_function_output`; `tests/compare_codex_responses.py` compares input conversion, tool schemas, normalization, and replay against the pinned transport | Implemented in scratch; buffered generic route only; failed, cancelled and other incomplete terminals are typed errors (`provider::responses_classifies_incomplete_and_failed_terminals`); `max_output_tokens` truncation with visible text and no function call continues up to 3 times, replaying each partial as an assistant message and adding the nudge from the second continuation (`provider::{buffered,streamed}_responses_continues_after_max_output_tokens`, `provider::responses_stops_continuing_after_three_attempts`), and content_filter returns the safety-filter reply with a generic provider label (`provider::responses_content_filter_returns_a_policy_reply`); gaps: reasoning-only truncation does not retry with reasoning off and a boosted cap, exhaustion errors instead of keeping the partial, and the refused turn is not dropped from history |
| Streamed generic Responses turns | `agent/transports/codex.py`, `agent/codex_runtime.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::streamed_codex_responses_*`; `tests/compare_codex_responses_stream.py` compares streamed input, terminal assembly, calls, and text with the pinned transport/assembler | Implemented in scratch; generic SSE slice |
| Context compaction (trigger, window, summary request, replacement history) | `agent/context_compressor.py` (`_compute_threshold_tokens`, `_find_tail_cut_by_tokens`, `_scan_window_handoffs`, `_build_summary_prompt`, `_summary_placement`, `_sanitize_tool_pairs`), `agent/model_metadata.py` (`estimate_messages_tokens_rough`), `agent/context_compressor_typed_input.py`, `hermes_cli/config_defaults.py` (`compression.*`) at `403e21026342e4fb5856fee10926213e10b9e678` | `crates/runtime/tests/compaction.rs`, `crates/cli/tests/compaction.rs`; `tests/compare_compaction_native.py` compares the Anthropic and Responses summary bodies with `build_anthropic_kwargs` and `_CodexCompletionsAdapter._build_responses_kwargs` over every compacting scenario; `crates/cli/tests/compaction.rs` and `gateway_compaction.rs` loopback tests; `tests/compare_compaction.py` runs the pinned `ContextCompressor` (lean mode) and `hermes compaction plan` over 16 transcripts and compares threshold, tail budget, token estimate, should-compress, window bounds, kept messages with summary placement, and the exact summarizer request (incl. iterative update) | Implemented for the default lean strategy on Chat Completions, Anthropic Messages and Responses (CLI and gateway turns); #207 added specialized stubs for remaining tools, duplicate-result back-references, image stripping/retirement and archive-before-stub pointers. Still open: `legacy` tail mode, input sampling above 160K chars, post-summary snapshot/anchor/recovery sections, hygiene-pass timeouts, micro and native compaction, system-prompt and tool-schema overhead in the estimate, streamed Responses summaries, `prompt_cache_key`, and Responses reasoning controls on the summary call; `auxiliary.compression` routes now include OAuth/pool providers and `key_cmd`/TLS/extra_body (#208/#224) |
| Providers, routing, context, memory, delegation | `agent/`, `providers/`, `plugins/` | Request and event replay, retry limits, cancellation, context and budget boundaries | Partial: provider catalogs/quirks/request policy/native Bedrock+Gemini+Vertex+Azure adapters/live catalogs+pricing/OAuth completion/prompt-cache lifecycle/aux client/goal+loop drivers/reliability ladders and background subagents are ported; remaining gaps are recorded in the reconciliation section and `docs/parity/*`. |
| Tools, approvals, execution backends | `tools/`, `approval/`, `terminal_backends/` | Catalog and result contracts, admission, capability scope, process cleanup | Partial: registry tools incl. execute_code, delegate_task, cronjob_manage, lsp_diagnostics, session_search, PDF/legacy-Office document toolchain, Docker/PTY/SSH/process depth, media/browser/computer-use/kanban/auxiliary tools, MCP interactive+sessions and shell guards are ported; gaps recorded in `docs/parity/*` and the reconciliation section. |
| Execution backend contract, registry and local backend | `terminal_backends/environment.py` (`BaseEnvironment` spawn/run/background/stdin/cwd/cleanup), `terminal_backends/backends.py` (`_ENV_BUILDERS`, `_REQUIREMENT_CHECKERS`), `terminal_backends/local.py`, `terminal_backends/process_registry*.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `exec::backend::tests::{local_is_the_default,unported_and_unknown_backends_fail_explicitly}`; `exec::registry::tests::{start_poll_and_exit,kill_takes_the_whole_group,wait_times_out_then_sees_exit,output_is_capped_to_the_rolling_tail,scoped_views_share_processes_but_only_see_their_own,dropping_the_registry_kills_running_groups,prunes_oldest_finished_over_the_cap,decoder_holds_split_characters,slices_like_python}`; `config::terminal::tests::{defaults_to_local,reads_the_backend}`; Docker tests in `exec::docker::tests`; PTY/SSH/process tests in `crates/tools/tests/terminal.rs` and `crates/cli/tests/terminal.rs` | Implemented for local, Docker (#203), local PTY (#200) and SSH (#318/#340/#350) backends behind the registry keyed by `terminal.backend`, plus profile sync, shell state/secrets, durable cwd, process notifications/watch/heartbeat/persist_on_release, output logs/receipts/processes.json recovery and verification evidence ledger (`docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`). Modal/Daytona/Vercel ship injectable seams only; non-Unix PTY/cloud SDK adapters/worker lifecycle remain open. |
| Gateway, adapters, service APIs, ACP, scheduling | `gateway/`, `tui_gateway/`, `acp_adapter/`, `cron/` | Identity, auth, framing, replay, duplicate delivery, job claims, restart | Partial: API sessions/jobs/capabilities/rooms/responses, dashboard auth/OIDC/PTY/WS/console/routes, Discord/Slack/Telegram/WhatsApp Cloud/Signal/Matrix/Mattermost/Teams/Email/SMS/IRC/Google Chat/ntfy, cron daemon/ticker/queue drain/drain worker, delivery ledger/mirror, MCP interactive/sessions and ACP relay are merged; remaining platform/route/authority gaps are listed in the reconciliation section and crate parity docs. |
| Platform delivery chunking | `gateway/platforms/base_chunking.py` (`chunk_markdown_message`), `gateway/platforms/helpers.py` (`fence_state_after`, `table_row_start`, `table_rollback_point`, `table_header_to_repeat`, `TABLE_SEPARATOR_RE`), `gateway/platforms/base.py` (`truncate_message`, `utf16_len`, `_custom_unit_to_cp`) at `403e21026342e4fb5856fee10926213e10b9e678` | `hermes_gateway::chunking::tests::{short_and_exact_messages_stay_in_one_chunk,pathological_small_limits_terminate_and_keep_every_character,a_fence_reopens_with_its_language_tag,a_split_retreats_before_a_markdown_link,escaped_brackets_are_plain_text,a_table_that_fits_moves_whole,an_oversized_table_repeats_its_header_and_keeps_rows_once,a_split_never_strands_a_header_without_rows,paragraph_mode_respects_the_limit_unless_an_atom_is_oversized,newline_mode_balances_every_chunk,paragraph_boundary_keeps_head_plus_tail,atoms_keep_a_fence_whole,streaming_fences_merge_and_separators_follow_the_boundary,greedy_packing_keeps_blocks_whole}`; the tests port upstream `test_platform_base.py` and `test_platform_base_chunk_tables.py` cases | Implemented for the transport-independent chunker: fences, inline code, links, pipe tables, indicators, UTF-16 measurement, the paragraph-atom and newline-preferred modes, greedy packing, fence balancing and streaming-fence merging. Inbound router, transport adapters, media fetch and delivery ledger were later merged; their remaining gaps are in the reconciliation section (`docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`, `docs/parity/PLATFORM_EXTENSIONS_GAPS.md`). |
| Plugins, skills, MCP, and catalogs | `plugins/`, `plugin-catalog/`, `skills/`, `optional-mcps/` | Discovery and install, lifecycle, permissions, inventory, compatibility worker | Partial: bounded external plugin host/lifecycle hooks/shell hooks/install+update+catalog+doctor+pack CLI, Skills Hub remote adapters/curator, MCP interactive OAuth/sampling/resources/lazy supervisor/lifecycle RPCs are merged; in-process Python plugins, PM dependency install, remote object-provider protocol and hub publish/snapshot remain open (`docs/parity/PLUGINS_CLI_PARITY.md`, `SKILLS_*`, `MCP_INTERACTIVE_PARITY_NOTES.md`). |
| TUI, dashboard, desktop, and accessibility | `ui-tui/`, `web/`, `apps/` | Interaction flows, keyboard and terminal handling, shared session state | Partial: TUI JSON-RPC core (`104` upstream methods + extensions), rich Ratatui TUI, dashboard OIDC/WS/PTY/console/ACP relay/admin routes, ACP stdio server and embedded client are merged; desktop shell, remaining 190 RPC methods/227 dashboard routes/SPA parity and UI gaps remain open (`crates/rpc/GAPS.md`, `crates/tui/GAPS.md`, `crates/gateway/DASHBOARD_PARITY.md`). |
| Packaging, releases, documentation and evals | `scripts/`, `docker/`, `nix/`, `website/`, `evals/` | Target install, upgrade, repair, rollback, distributions and benchmark evidence | Partial: backup/restore depth, uninstall cleanup, update verification/hooks, verify evidence ledger, security audit/posture, gateway service management/supervision and OTLP export are merged; installer/release/docs/evals/batch/trajectory compressor and macOS Arm64 release verification remain open (`docs/parity/PACKAGING_OPERATIONS_PARITY.md`, `AGENT_OBSERVABILITY_PARITY.md`). |

Empty / thinking-only replies (`agent/turn_empty_response.py`) share `model/truncation.rs::EmptyLadder` across chat-completions, Anthropic and Responses: one post-tool nudge, then two thinking-only completion nudges, suffixed onto the tail message for that request only (`thinking_only_nudge::{thinking_only_replies_get_two_request_only_completion_nudges,the_ladder_ends_after_two_nudges_with_the_empty_response_error}`, `provider::{buffered,streamed}_responses_keeps_reasoning_only_turns` and the `model::truncation` ladder unit test). Gaps: paid empty-response retries with backoff, fallback provider, housekeeping reuse, machinery quiet exit, `(empty)` sentinel, reasoning display.

Chat-completions and Anthropic Messages truncation (`agent/turn_truncation.py`, `turn_response_check.py`) is shared in `model/truncation.rs`: text truncation continues with the output-limit nudge (up to 4 truncations, then the stitched partial or the no-visible-text copy; `length_continuation::{text_truncation_is_continued_with_the_output_limit_nudge,reasoning_only_truncation_continues_with_just_the_nudge,the_fourth_truncation_keeps_the_stitched_partial,a_ceiling_with_no_visible_text_explains_itself}`), thinking-tag-only truncation is not continued (`thinking_that_ate_the_budget_is_not_continued`), truncated tool calls retry 4 times with the boosted cap and then refuse (`truncated_tool_calls_retry_with_a_boosted_cap_then_refuse`), content_filter and Anthropic `refusal` return the safety-filter reply (`refusals_become_a_policy_reply`), and `model_context_window_exceeded` counts as truncation (`anthropic_context_window_stop_counts_as_truncation`). Streamed fragments are not re-joined, so the seam newline is emitted before the next attempt. Repetition guard (`agent/repetition_guard.py`, `model/repetition.rs`): a repetition-dominated truncated fragment aborts before continuation, a runaway completed reply (16,000+ chars) is discarded and the chat-completions stream is cut mid-loop, all with upstream's `Repetition Detected` copy (`length_continuation::{repetition_dominated_truncation_aborts_before_any_continuation,short_repetitive_truncation_is_still_continued,runaway_completed_reply_is_discarded_at_stop_scale,live_chat_stream_loop_is_cut,live_anthropic_stream_loop_is_cut,live_chat_reasoning_loop_is_cut,runaway_responses_reply_is_discarded_at_stop_scale}` and `model::repetition` unit tests; Responses has the stop-path discard only, as upstream watches no Responses stream and aborts no Codex incomplete continuation); upstream has no identical-tool-call guard. Anthropic thinking deltas are watched too (`anthropic_thinking::live_thinking_loop_is_cut`). Gaps: chat reasoning_details watch, failure_reason stamping, interrupt-checkpoint loop replacement, window-filled notice, Ollama/GLM stop rewrite, fallback chain on content filter, reasoning-off retry, refused turn kept in history, text already streamed before a cut tool call stays visible.

Credential pool admin (`hermes_cli/auth_commands.py`, `agent/credential_pool_admin.py`): `auth add --priority`/`auth priority` use `Pool::move_entry` (clamped zero-based placement, contiguous renumber, stderr clamp/strategy notes as `_report_priority`); `auth logout`, `hermes logout [--provider]` and the deprecated `hermes login` follow `clear_provider_auth`/`logout_command`/`login_command` (`auth_cmd.rs`, `pool::clear_provider_auth`; `auth_logout_command` and `logout_command` print `Logged out of <name>.` and reset `model.provider` to `auto`). `ANTHROPIC_TOKEN`/`CLAUDE_CODE_OAUTH_TOKEN` are read ahead of `ANTHROPIC_API_KEY` for the official endpoint (`resolve_anthropic_token`) and `sk-ant-oat*`-style tokens go out as Bearer with the Claude Code betas and identity (`_auth_style` oauth). `auth status`, `auth disconnect` (upstream's refusal), `auth upgrade` (plain Nous device-code sign-in), the `--sub` refusal, the Nous free-tier logout guard with shared-store removal, `suppressed_sources` (`suppress_credential_source`/`unsuppress`, written by `auth remove` of an `env:` row and cleared by `auth add`), `ProviderProfile.display_name` (`PROVIDER_REGISTRY` names) and the Anthropic PKCE login (`run_hermes_oauth_login_pure`: authorize link, pasted `code#state`, JSON exchange at `platform.claude.com` then `console.anthropic.com`, `manual:hermes_pkce` pool entry with refresh; `oauth::anthropic::tests` exchange against a loopback server) with Claude Code's credentials file/keychain as the last ambient key. Gaps: guest minting and connector handoff (`anon_auth.py`, `guest_handoff.py`: need the NAS service and its deployment secret), Nous grant-expiry lines, plugin-provider dispatch, the pool has no env seeding so suppression is stored but nothing re-seeds yet, other providers' OAuth logins.


Record comparison failures and unavailable live credentials as open items.
Normalize nondeterministic values only where the underlying contract allows it.
Full parity requires verification evidence across the complete feature inventory.

## Scripted turn foundation

Use an explicit state directory for the Rust fixture profile. The CLI accepts
`chat -q TEXT --fixture PATH`, `--resume SESSION_ID`, and `--json`. Each fixture
step supplies a text reply as chunks or a batch of calls to the pure
`fixture_echo` tool. The transcript command exposes the logical fixture history.
The first-party Rust build uses the workspace's forbidden unsafe lint.

With the pinned Python checkout initialized via
`uv sync --locked --no-default-groups --group dev`, run the direct comparison
from the Rust checkout:

```sh
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_scripted_turn.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The comparison runs the Python AIAgent with the OpenAI client and tool dispatch
scripted. It checks final response, ordered message content, tool call ID, name
and arguments, tool result, and persisted history across resume. Rust integration
tests also cover output event order, prior history and unanswered input after a
fixture failure, and contention between two opens of the same session.

Rust and upstream both save user input before the first model request. The
loopback differential reads both databases when the provider receives the
request. After a failed request, `chat --resume SESSION_ID --retry` reuses the
last unanswered user input without appending it again. A completed session
tail rejects this retry. This flag is a Rust CLI recovery entry point.

The runtime saves the fixture tool batch before invocation and each result
before its completion event. Retry reuses saved results and invokes only the
unfinished calls from that batch. Recovering an unrecorded fixture invocation
is safe because fixture tools have no external effects.

The runtime's external dispatcher contract commits one start checkpoint per
session before invocation. SQLite clears it and saves the result in one
transaction. If a session is reopened with the checkpoint still present,
retry saves a tool result with `effect_disposition: unknown` and the pinned
upstream's warning text, then continues with any calls that had not started.
This matches the unknown-effect result in `agent/replay_cleanup.py` while
using Rust's per-call checkpoint to distinguish started and queued calls.
The OpenAI-compatible adapter sends the warning as ordinary tool result
content. A SQLite integration test injects cancellation and a result commit
failure after a simulated effect, then verifies the model sees the original
call ID and warning and the effect runs once. Live production dispatch and
tool-specific reconciliation remain open.

## Session identity

New interactive sessions use the pinned CLI's local timestamp and six lowercase
hex digits. The store treats session IDs as opaque text and retains imported or
previously created spellings. Lease filenames use a SHA-256 digest of the exact ID to avoid case folding,
injected separators, and path-length limits. Canonical UUIDs retain their
original lock filename for compatibility with earlier fixture builds. A new-session collision returns an error and leaves the existing rows
available for resume.

The comparison harness checks the new ID against upstream's recognizer and
interactive suffix width. SQLite tests cover existing UUIDs, upstream-shaped
IDs, and IDs containing a path separator. Gateway, cron, ACP, and API-specific
minting and session lineage remain separate features.

`hermes import-session --source SNAPSHOT --session ID` reads one Python Hermes
SQLite snapshot with an immutable, read-only SQLite URI and imports ordered `user` and `assistant`
text rows into the selected Rust profile using the exact session ID. The importer refuses duplicate IDs and commits the full batch in one
Rust SQLite transaction. The importer rejects `-wal`, `-shm`, or `-journal` sidecars and reads
schema, session, and rows in one read transaction. `tests/compare_session_import.py`
creates a real store through pinned `hermes_state.SessionDB`, uses Python's
SQLite backup API to create the standalone input snapshot, and compares the
result with the Python transcript API and legacy schema rows. It also injects
a destination write failure after initial rows and verifies transaction
rollback, checks unsupported-row and duplicate refusal, and verifies source
directory entries and file bytes remain unchanged.
The importer decodes Hermes' reserved JSON string marker as the pinned reader
does. Completed tool batches preserve call IDs, names, JSON argument values,
assistant preamble, result text, and adjacent result order. The runtime
checks complete call and result ID sets when resuming a completed batch and
preserves ordered-prefix checks for in-progress checkpoint recovery. The
pinned differential verifies that out-of-order completed results survive
import and resume without replay. Malformed, orphaned, duplicate, and
incomplete tool batches are refused before destination writes.

`import-sessions --source SNAPSHOT --session ID --session ID` reads the
selected sessions through one immutable SQLite transaction. It acquires
destination leases in a consistent order and commits every session in a
single transaction. The differential verifies rollback on a mid-batch
failure, duplicate refusal, exact IDs, and selected-profile isolation.

Timestamps, reasoning, structured content, sidecar-backed databases, session
metadata, lineage, and profile migration remain open.

## Named profile selection

The fixture CLI resolves an explicit `--profile` or `-p` before a pinned launch
profile or the root's sticky `active_profile`. Each named profile has separate
SQLite and lock files under the Rust state root. `profile create`, `profile use`,
and `profile list` operate on that root. CLI tests cover missing saved profiles,
explicit override, and linked files and directories. Use a separate
`HERMES_RUST_HOME` for the Rust installation.

Run the direct comparison against the same upstream environment as the turn
comparison:

```sh
/path/to/hermes-upstream/.venv/bin/python tests/compare_profile_selection.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

This verifies selection precedence and root layout for the fixture CLI. Profile
creation currently publishes the config marker atomically. Recovery from an
interruption before marker publication, the full upstream identity-marker and
tombstone rules, profile cloning, gateway lifecycle, launcher spelling, and
credential handling remain open. The Rust store rejects preexisting symlinks and reparse points and rejects
hard links on Unix. This scope assumes the Rust profile tree is owned by the
launching account. Concurrent hostile filesystem replacement and Windows hard
link detection remain open.

## Profile model settings

The CLI can fill missing flags from the selected profile's model ID, base URL,
and API mode. It accepts the pinned model ID and endpoint aliases. When both
`--model` and `--base-url` are explicit, profile defaults are skipped, so only
an explicit CLI `--api-mode` overrides URL inference. Otherwise CLI mode takes
precedence over configured `model.api_mode`; when neither is supplied, the
selected base URL determines the mode. Exact `api.anthropic.com`
and paths ending in `/anthropic` or `/anthropic/v1` use Anthropic Messages;
`api.kimi.com/coding` uses Messages as well. OpenAI's official API host family
and the pinned `api.x.ai`, `api.meta.ai`, and `api.router.com` hosts use
Responses. `api.actual.inc` and other generic endpoints use Chat Completions.
Host checks parse the URL and reject lookalike names and path-only host spoofs.
The existing fixture path stays independent of provider settings.

The Anthropic differential can launch through these settings with
`--from-profile` and compares the resulting request to the pinned adapter.
Implicit provider discovery, provider-defined endpoint defaults, managed
configuration, environment interpolation, and model inference remain open.

## Buffered generic OpenAI Responses

`--api-mode codex_responses` sends buffered requests to `<base_url>/responses`
with `store: false`, converted function schemas, and the generic Responses input
items. `HERMES_RESPONSES_API_KEY` supplies bearer authentication to compatible
endpoints. Ambient `OPENAI_API_KEY` is sent only to HTTPS hosts in OpenAI's
official API host family. Text output, assistant
text preceding a function-call batch, and ordered `function_call_output` replay
are supported. This is a generic Responses endpoint slice; it does not implement
Codex OAuth or Codex-specific connection/session headers.

Reasoning items that carry `encrypted_content` (buffered output or streamed
`output_item.done` / terminal output; `rs_tmp_` ids skipped) are stored on the
assistant message (`reasoning`, serialized only when non-empty) with their
output index, so they survive the session store and `--resume`. Replay emits
`{type: reasoning, encrypted_content, summary}` before the assistant text and
calls, drops `id`, deduplicates by id, and uses a `" "` follower for
reasoning-only text turns, as upstream does. A reasoning item that followed a
function call in the response is replayed after that call (each stored item
records how many calls preceded it, standing in for upstream's per-call
`_codex_output_index`). An assistant turn with empty text and no replayable
reasoning is omitted from the input, as upstream does.

Requests follow `_reasoning_fields` for the generic branch. The profile's
`agent.reasoning_effort` is parsed like `parse_reasoning_effort` (levels
`minimal` to `ultra`, `none`/`false`/`off`/`disabled` disable, the
`{enabled, effort}` mapping form, unknown values fall back to `medium`). Enabled
requests send `reasoning: {effort, summary: "auto"}` plus
`include: ["reasoning.encrypted_content"]`, with the effort clamped to the
nearest weaker level of the model's vocabulary (`codex_supported_efforts`,
Astra tiers, and no `reasoning` field for chat-era OpenAI models on
`api.openai.com`). A disabled request sends `reasoning: {effort: "none"}` and
`include: []` when the vocabulary has `none`, and only `include: []` otherwise.
A completed reasoning-only response is not committed: as in upstream's empty
response recovery, the request is retried with the tail user or tool message
suffixed by the completion nudge (preceded by the tool nudge when the last
message was a tool result), at most twice, after which the turn ends as an empty
response. Open: issuer/model stamping, `agent.reasoning_overrides`,
profile-declared vocabularies, `reasoning.context`, xAI and profile-reasoning
routes, compaction items, message-item id replay, the remaining empty-response
ladder (empty-retry budget, fallback), and the `invalid_encrypted_content`
retry ladder.

`provider::codex_responses_preserves_preamble_and_replays_function_output`
checks the request path, tool schema, preamble, function call, replayed result,
and final response against a loopback server. Additional integration cases
verify key isolation and reject an incomplete response containing a complete
function call. Buffered tool dispatch requires `status: completed`, completed
function-call status when present, and valid JSON arguments. The pinned differential compares
input conversion, schema conversion, normalization, and tool replay:

```sh
/path/to/hermes-upstream/.venv/bin/python tests/compare_codex_responses.py \
  --upstream /path/to/hermes-upstream --rust-binary /path/to/hermes
```

OAuth, reasoning controls and encrypted reasoning replay, request instruction
assembly, endpoint-specific field quirks, usage, automatic routing, retries and
fallback remain open.

With `--stream`, Responses text deltas are written as received. Tool calls are
assembled from the nonempty terminal output when supplied, or from finished
`response.output_item.done` items when a compatible endpoint omits it. Pending
argument fragments alone never become calls. They become dispatchable only after
a successful `response.completed` event. `response.failed`,
`response.incomplete`, SSE error events, and streams that end before the success
terminal fail the model call. The focused integration tests cover a text preamble
plus tool batch, pending calls missing from final output, omitted terminal output
with only some calls completed, successful answer, truncated stream, and failed
terminal event.
The differential uses the pinned `ResponsesApiTransport` and
`_CodexResponseAssembler` to compare request inputs, function schemas, normalized
calls, and final answer. Codex OAuth, issuer and endpoint behavior, reasoning,
encrypted replay, retry/fallback, and usage remain open.

## OpenAI-compatible text turns

`hermes --state-dir PATH chat -q QUERY --model MODEL --base-url URL` sends a
non-streaming Chat Completions request to an explicitly selected endpoint.
Set `HERMES_CHAT_COMPLETIONS_API_KEY` to supply a bearer token for that endpoint.
The adapter uses HTTPS or loopback HTTP and rejects redirects. It replays text
sessions and commits completed assistant replies to the selected Rust profile.
Use `--stream` to opt into text deltas over Server-Sent Events. A streamed
reply needs a successful stop frame before it can be persisted. Use `--fixture-tools` to expose the side-effect-free `fixture_echo` tool
in buffered or streamed mode. Keep that flag when resuming a tool session.
Mixed text and tool responses, production tools, model routing, and upstream configuration
and credential resolution remain separate features.

Run the differential comparison with the pinned upstream virtual environment.
Append `--stream` to exercise streaming and `--fixture-tools` to compare
tool invocation, result replay, and resume:

```sh
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_chat_completions.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

## Buffered Anthropic Messages

`chat --api-mode anthropic_messages --model MODEL --base-url URL` sends
buffered Messages requests. For the exact official HTTPS API host
`api.anthropic.com`, it accepts `HERMES_ANTHROPIC_MESSAGES_API_KEY` (preferred)
or `ANTHROPIC_API_KEY`. Custom Anthropic-compatible endpoints receive only
`HERMES_ANTHROPIC_MESSAGES_API_KEY`; the ambient standard key is withheld.
Explicit mode selection leaves prior Chat Completions invocations working. The
client uses the pinned model output-token table, native tool schemas, and
ordered tool-result blocks in the following user message.

### Anthropic prompt caching

Messages requests carry `cache_control` breakpoints as upstream's
`apply_anthropic_cache_control` and `build_prompt_cache_plan` place them in the
native layout (`agent/prompt_caching.py`, `anthropic_prompt_cache_policy` in
`agent/agent_runtime_helpers.py`). Without a tools array on a gateway, the
system prompt becomes a single marked text block and the last three history
messages carry the rest (four markers; without a system prompt, the last four
messages). A user turn becomes a marked text block, a tool result carries the
marker on its `tool_result`, and a tool-calling turn marks its text block, else
its last `tool_use`. Consecutive tool results merge into one user message and
keep their own markers. On the exact host `api.anthropic.com` with tools, the
tool-cache layout applies: the last tool and the last two completed
transactions are marked (the system prompt is not, since no static prefix
exists), with ends of tool runs and ordinary turns selected as upstream's
`_completed_transaction_endpoint_indexes` does. Compaction summary requests
stay unmarked, as upstream's one-shot rule leaves them.

Caching is on for `api.anthropic.com`, any Claude model behind an
Anthropic-wire gateway, and MiniMax M2 on `api.minimax.io` / `api.minimaxi.com`;
off for MiniMax-M3 and every other model. `prompt_caching.cache_ttl` accepts
`auto` (default), `5m`, `1h`; false, null, `off`, `none`, `no`, `disabled`
turn caching off, and unknown values keep `5m`. `1h` writes `{"type":
"ephemeral", "ttl": "1h"}` and is clamped to `5m` for Qwen models. `auto`
starts on 5m, as upstream's adaptive start tier does.
`tests/compare_anthropic_messages.py` places upstream's plan on the same
transcript, with and without a persona, buffered and streamed. Rust unit tests
hand-derive the tool-cache layout, merges, TTL clamp and disabled routes.

Endpoint-inferred Anthropic Messages routes apply `route_ttl_ceilings` to
explicit hour markers. Overrides resolve by the canonical Anthropic or MiniMax
label and then hostname.

Open: the `auto` upgrade to 1h after a 5-minute idle gap and machine-paced
source detection, named-provider overrides and provider-profile
ceilings, provider-name based routes (provider `anthropic`/`minimax`, Bedrock),
per-model custom-provider `prompt_caching` capabilities, the static system
prefix and session-prompt boundary splits, scaffold splitting, and the
keep-alive warmer.

`tests/compare_anthropic_messages.py` compares two loopback requests, a
parallel tool batch, and a multi-block text response against the pinned
`AnthropicTransport`. The Rust fixture checks the request path and headers.
Automatic endpoint selection, OAuth, and thinking,
and live service validation remain open.

OpenAI-compatible buffered and streamed replies and buffered Anthropic
replies preserve assistant text alongside the tool batch. SQLite stores
the text with the recorded calls, including across interrupted tool runs.
Existing transcript rows without preambles remain readable. The terminal
shows the preamble before tool output and separates it from the committed
response. Anthropic comparisons cover text preceding native tool blocks.
Anthropic's interleaved text and tool ordering requires separate support.

With `--stream`, Anthropic text is emitted as it arrives and tool arguments
are decoded from block fragments. The adapter requires `message_stop` before
committing the reply or dispatching its tools. The shared response byte limit
applies to the stream. The loopback comparison exercises sequential blocks
and parallel calls. A Rust test closes the stream after the tool stop reason
and confirms the call does not run. Stream retries and provider fallbacks
remain open.

## Tool configuration CLI

`hermes tools list|enable|disable --platform` reads and writes `platform_toolsets.<platform>`
through the registry's toolset names, validates unknown names, preserves comments, and reports
each runtime's default when no explicit list exists: the chat CLI's (todo, clarify, memory,
skills) and the API server's (todo, memory, skills, web). Composite entries (`hermes`,
`hermes-cli`, `hermes-<platform>`) expand to that default, and enabling a toolset the port's
runtime does not take from config (cli: file, terminal, web, session_search; api_server:
clarify, file, terminal, session_search) saves it and says it stays inactive.
The bare command and `--summary` print enabled toolsets per known platform. Evidence:
`tools_cli::{list_shows_the_ported_toolsets_and_default_enablement,
disable_and_enable_write_the_platform_list_and_keep_comments,
explicit_platform_lists_are_respected, unknown_toolsets_and_post_setup_are_refused,
summary_and_bare_command_report_enabled_toolsets}` and `tools_cmd::tests::{
defaults_follow_what_each_runtime_offers,composite_names_expand_and_keep_other_entries}`. Upstream
sources: `hermes_cli/subcommands/tools.py` and
`hermes_cli/tools_config_mcp.py::tools_disable_enable_command`. Open gaps: the interactive
configuration UI, provider post-setup hooks, upstream platform-scoped toolset restrictions,
MCP `server:tool` targets, bundle expansion and `agent.disabled_toolsets` stripping.

## Clarify tool

The native `clarify` tool mirrors `tools/clarify_tool.py`: 1–5 questions per call, at most
four choices, 8,000-character choices, blank-choice and shape refusals with upstream wording,
the first choice marked `(Recommended)` (a lone choice is untouched), redacted display copy
that maps a picked label back to the raw choice, and result JSON carrying
`answered`/`skipped`/`unanswered` plus `outcome` and an optional `notice`. The interactive CLI
renders numbered choices, an `Other` free-text row, comma-separated multi-select tokens, and
treats EOF as a cancelled form. Without a prompt the tool returns upstream's
`Clarify tool is not available in this execution context.` Evidence:
`clarify::{schema_matches_upstream_limits,validation_rejects_upstream_shapes,
recommended_label_is_added_and_stripped,result_reports_answered_skipped_and_unanswered,
unanswered_and_notice_are_reported,missing_prompt_returns_the_unavailable_error,
prompt_answers_are_used}` and `interactive_chat::clarify_prompts_on_stdin_and_returns_the_answer`.
Upstream source: `tools/clarify_tool.py` at the pinned commit. Open gaps: the gateway
blocking clarify queue (inline buttons and text fallback, authority checks, timeout and
interrupt withdrawal), the TUI form, the human-input observer hook, and one-shot/automated
surfaces.

## Native todo toolset

Use `chat --toolset todo` to expose the pinned upstream's `todo_list` schema.
The selected toolsets feed both the OpenAI-compatible provider request and
runtime dispatch. Session-local updates produce revisioned snapshots in
ordinary tool results. A later call restores the newest usable snapshot
paired to a Todo tool call in that session.

The pinned `tools/todo_tool.py` differential covers replace, merge, priority
ordering, nesting, rejected-write rollback, reads, and authoritative clears
across CLI process restarts. It also checks session isolation and rejects calls
to the disabled toolset. The provider integration test verifies that the
advertised schema and resulting tool response are sent over the normal API
path.

```sh
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_todo.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The Rust CLI enables this toolset explicitly while provider defaults and tool
deferral remain open. Context-compaction injection, the tool-call bridge,
client revision events, and permissive coercion for out-of-schema argument
types remain open.

## External tool approval

The runtime asks the dispatcher for approval of the exact external call and
session after persisting intent and before emitting a start event or writing an
execution checkpoint. A dispatcher with no approval channel defaults to refusal.
The runtime persists a paired JSON error with `effect_disposition: none` before
reporting the call blocked. Approval in progress is cancellable and a queued
call asks again on retry. A recorded refusal survives retry alongside ordinary
tool results.

This matches the default unattended refusal and explicit denial behavior
exercised by the pinned Python `tests/tools/test_request_tool_approval.py`, and
the blocked-result contract in `agent/tool_executor.py`. Rust integration
tests exercise a refusal followed by an approved invocation, a model-provided
approval flag, cancellation before execution, and a resumed session without an
approval channel. Rust supplies its own refusal wording.

The shared runtime approval service takes a handler-owned request and a trusted
async prompt. An affirmative one-time answer allows the current call. A session
answer caches the handler's tool and rule pair for the live conversation. Hosts
bind the service to one profile and session and drop it when the conversation
closes. A timeout withdraws the prompt and produces a no-effect refusal distinct
from explicit denial and an absent channel. A handler can restrict the choice to
one-time approval. The service rejects a wider grant for such requests.

Compare `approval/gate.py::_run_approval_gate` and `approval/prompt.py` at the
pinned revision. `cargo test --locked -p hermes-runtime --test approval`
checks once, session cache hits, scope isolation, unanswered timeout, and
unavailable or denied prompts. The reference tests run with
`python -m pytest -q tests/tools/test_request_tool_approval.py
tests/tools/test_approval_answer_allowlist.py`. Rust keys session grants by tool
and rule and rejects an out-of-scope answer from the transport.

Permanent grants are exact tool and rule pairs in the selected profile's SQLite
store. A handler can allow an `always` answer and the runtime requires that grant
to commit before returning approval. `hermes --profile NAME approvals list`
shows stored grants and `hermes --profile NAME approvals revoke TOOL RULE`
withdraws one. New decisions read the store directly, so revocation takes effect
in a running process. A permanent decision does not create a second session
grant. The pinned Python implementation stores `command_allowlist` in YAML and
also records a session grant for an `always` decision. Migration of those
entries is pending.

`cargo test --locked -p hermes-sqlite --test approval_grants` covers reopening
the store, using the grant in another conversation of the same profile, scope
limits, and immediate revocation. Compare the pinned Python tests in
`tests/approval/test_approval_profile_config_paths.py`,
`tests/approval/test_permanent_allowlist_live_reload.py`, and
`tests/approval/test_permanent_allowlist_reconcile.py`. The gateway prompt
transport is ported (see Gateway tool calls); the CLI prompt, other production
external tools, and tool-specific scope rules remain open.

`hermes --profile NAME approvals policy` reads the profile's `config.yaml` and
reports the normalized approval mode, timeout, and unattended settings without
opening SQLite. Rust preserves upstream's YAML 1.1 boolean handling for the
mode fields, including distinct plain and quoted `off` values for unattended
settings. Timeout durations clamp to the upstream platform limit and negative
values become zero before being handed to a Rust wait.

```sh
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_approval_policy.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The nine cases compare against the actual `approval/context.py` getters for
each case. Rust reports invalid YAML as an error. Full configuration precedence,
YAML merges, and remaining policy fields remain open.

### Approval settings on workspace writes

Workspace `write_file` and `patch` resolve their approval in a single-query
(`chat -q`) session in the order of `approval/gate.py::_run_approval_gate`:
`HERMES_YOLO_MODE` (`1`, `true`, `yes`, `on`) or `approvals.mode: off` approve,
then `approvals.single_query_mode` approves or refuses. `smart` and `manual`
behave alike here, as upstream's gate does outside command scanning. A refusal
persists a no-effect result before the tool starts.

Rust diverges deliberately: upstream's file tools gate only `~/.ssh/config` and
shell startup files (`tools/file_tools_write_guards.py::
_check_approval_required_write`) and write ordinary workspace files without
asking. Rust refuses ordinary writes unless a setting approves them, and
hard-denies `.ssh` and the startup filenames regardless of settings. Rust words
its own refusal. `hermes chat` without `-q` is interactive and prompts on the
terminal (see "Interactive chat"); the gateway prompts on streamed requests and resolves buffered
ones from `approvals.unattended_mode`. An explicit `cron run` resolves them
from `approvals.cron_mode`, which upstream evaluates ahead of a platform marker
(`approval/gate.py::_unattended_contexts`). Rust cron runs expose no workspace
tools yet, so the wiring is covered by unit tests of the mode selection.

### Interactive chat

`hermes chat` without `-q` (or `--retry`) is a minimal line-oriented session,
not upstream's prompt_toolkit TUI. It reads one user turn per stdin line (blank
lines skipped), streams each reply, keeps one session across turns (`--resume`
continues an existing one), and ends at EOF, `/exit` or `/quit`. A `> ` prompt
is printed to stderr only when stdin is a terminal, so piped stdin works for
tests and scripts. A failed turn prints `Error: ...` to stderr and the session
continues. Ctrl-C cancels the running turn.

Workspace `write_file`/`patch` and flagged `terminal` commands prompt with the
classic CLI's plain `input()` surface (`approval/prompt.py::_ask_human`, strings
from `locales/en.yaml`): the `DANGEROUS COMMAND` header, a `[o]nce | [s]ession |
[a]lways | [d]eny` menu (`[o]nce | [d]eny` when the handler grants one call
only), `o/once`, `s/session`, `a/always` answers, anything else (including an
empty line) deny, and the `Allowed once`, `Allowed for this session`, `Added to
permanent allowlist`, `Denied` confirmations. EOF at the prompt prints
`Cancelled` and blocks the call. `approvals.timeout` bounds the wait; on expiry
the `No answer in 5 minutes` notice prints and the call is blocked as timed
out. `always` persists a per-profile grant (`approvals list`). yolo and
`approvals.mode: off` approve without asking, as in the gateway path.

```sh
cargo test --locked -p hermes-cli --test interactive_chat
```

Slash commands (`src/slash.rs`, `src/slash_registry.rs`, `src/interactive.rs`):
the registry is the upstream `COMMAND_REGISTRY` copied whole, so aliases, unique
prefix expansion (`/hel` runs `/help`), the `Unknown command /x - nothing was
sent.` hint with the `difflib` close match, the ambiguity notice and the
gateway-only notice match `process_command`. Ported, with upstream strings from
`locales/en.yaml`:

- `/help [filter|skills]` renders the boxed header and `-- Section --` rows
  (`usage:` and `alias for` suffixes, the Context and Background sub-groups) for
  the ported commands only; `/help skills` always reports no skill commands.
- `/new [title]` and `/reset`: a fresh session ID, empty history, reset
  per-session approval grants, and a system prompt rebuilt from the current
  memory and persona. `now`, `--yes` and `-y` are removed wherever they occur
  among the arguments, case-insensitively. A valid title is sanitized, checked
  for duplicates, queued until the first message creates the session row, and
  then saved; invalid, empty-after-cleanup, or conflicting titles start the
  session untitled with the upstream warning.
  `/clear` does the same and prints the fresh-start line (and clears a terminal).
- `/history`: the boxed conversation view with 400-character previews, tool
  messages collapsed into `[Tools]`, and the tool-call count for text-less
  assistant turns.
- `/usage`: the session token table from the durable `session_metadata` totals
  (`Input`, `Output`, reasoning subset, prompt/completion/total, API calls,
  duration). `Current context` is a `~` estimate of the compacted history
  against `model.context_length`. `/usage reset` reports an unknown subcommand.
- `/compress` (alias `/compact`): the bare form summarizes the whole compacted
  history now (no threshold, no failure cooldown), saves the compaction, rebuilds
  the system prompt, and prints the upstream headline, `Approx request size`
  line and note for the compressed, fallback, aborted, refused and no-op
  outcomes. Fewer than 4 messages or no turn yet prints the upstream notices.
- `/model` (no arguments) prints the configured model name. `/model <name>`
  switches the model name on the current route; `--provider <slug>` (custom
  `providers:` / `custom_providers:` entries, then the built-ins `openrouter` and
  `anthropic` with upstream's aliases `openai` (legacy alias of openrouter), `claude`,
  `claude-code`; the key comes from `OPENROUTER_API_KEY` / `ANTHROPIC_API_KEY`, a missing
  one is refused, `OPENROUTER_BASE_URL` overrides the endpoint) rebuilds the client on that entry's
  endpoint, key, headers and api mode (`--provider` alone uses the entry's `model`);
  `reset` rebuilds on config.yaml's `model.default` / `model.provider` (a no-op notice
  when already there); `--once` restores the displaced route after the next turn;
  `--session` is explicit session scope; `--global` persists `model.default` and
  `model.provider` through `profiles::set_config_value` (a rebuilt route also writes
  `model.base_url` / `model.api_mode`, replacing the old provider's, and a built-in target drops a
  stale inline `api_key` / `key_env` / `api_key_env`, as `model_selection_config_updates`), which re-reads the edit with the
  real parser before writing (a failure keeps the switch session-only and says so).
  A first switch with no configured `model.default` / `model.provider`, or
  `model.persist_switch_by_default: true`, persists, as `resolve_persist_behavior` does. Output is `Model switched`, the `Provider:` line and
  the scope line; a non-`--once` switch records the model and route (`provider`,
  `base_url`, `api_mode`, never a key) in the session row's `model` and `model_config`
  (both the nested `gateway_runtime` and top-level shapes), and the next user message
  carries upstream's `[Note: model was just switched from A to B via P. ...]` prefix,
  API-local: `ChatModel::set_api_note` prefixes the newest user message in each request of
  that turn only and the stored transcript never holds it.
  The system prompt is not rebuilt (upstream keeps it across a switch). Gaps: `--reasoning`,
  `--refresh`, `--runtime`, the picker, provider slugs beyond openrouter/anthropic, the
  context/capability summary lines and the expensive-model confirmation are open. `ChatModel::set_name` keeps the endpoint and key of the current
  route.
- `/approvals` prints `Approval mode: <mode> (persistent profile setting).`;
  `/approvals manual|smart|off` persists `approvals.mode` in the profile
  `config.yaml` (in-place text edit that keeps comments; flow and block mappings;
  an unsupported shape reports `Failed to save approval mode`) and re-reads the
  effective mode; other values print the usage line. Managed-scope policy is open.
- `/status` prints the `Hermes CLI Status` block: session ID, path, title, model
  with the provider (`unknown` when none is configured), a `Reasoning:` line when
  `agent.reasoning_effort` / `reasoning_overrides` configure one for the model, approvals,
  a `Context:` line once a turn has run (`N% left · used / window tokens used`, where
  `used` is the same rough estimate `/context` makes, not a provider-reported count),
  created, last activity (the REPL start time; no stored activity stamp), lifetime tokens
  and `Agent Running: No`. The yolo-bypass line, the reasoning display suffix and the
  egress section are open.
- `/yolo` flips an in-memory session bypass, as upstream's `_toggle_yolo` does for
  `approval.gate._session_yolo`: it prints `YOLO mode ON/OFF` and skips the dangerous
  command prompt and the external-tool prompt for the rest of the session, below the
  hardline floor. A `HERMES_YOLO_MODE` truthy through the profile `.env` or process
  environment prints the "locked ON" notice instead. Nothing writes the environment.
  `/new` and `/resume` start with the bypass off. Gaps: the bypass is not persisted in
  session metadata or restored on resume, the state word has no ANSI color, and the
  `/status` yolo line is open.
- `/memory [pending|approve|reject|approval]` follows `handle_pending_subcommand` for
  memory: the `memory.write_approval = on|off` state plus pending list, `reject <id|all>`
  deleting `<profile>/pending/memory/<id>.json`, `approval <on|off>` persisting
  `memory.write_approval` in `config.yaml` (comment-preserving edit), and the usage and
  unknown-subcommand lines. With `memory.write_approval` on (read when the store loads),
  the memory tool stages every well-formed write to `<profile>/pending/memory/<id>.json`
  and `approve <id|all>` replays the payload (`apply_memory_pending`) then deletes the
  record. The gate is re-read from `config.yaml` on every call (so `/memory approval on`
  applies mid-session); writes are dry-run validated (limits, threat scan, matching)
  before staging, and patch/remove records pin `matched_entry`, which `approve` checks
  is still present. Background-review writes carry origin `background_review` (`[auto]`); the memory store re-reads
  its entries from disk before each write so a review write is never overwritten. Gaps: batch pins
  are computed against the pre-batch entries only.
- `/version` and `/v` display the Rust package version and build target.
  Python release channel, install type, and Git metadata remain open.
- `/title [name]` prints the active session ID and title, or sanitizes and saves
  a unique title in `session_metadata`; before the first message it queues the
  title in memory and applies it after the session row is created.
- `/resume <target>` resolves exact ID, exact title, or a unique ID prefix, then opens an existing profile-local session with
  `SqliteSession::open(..., resume=true)`, so the target's SQLite session lease
  is acquired before any live REPL state changes. The target's stored prompt
  (or a prompt rebuilt from its legacy memory snapshot) is prepared first. On
  success, the REPL swaps the session and prompt, starts a new duration clock,
  clears pending title/agent state and workspace read baselines, resets the
  current tool approval context and memory snapshot, scopes terminal process
  management to the target ID, and binds in-memory approvals to that ID. The
  old process registry remains alive under the REPL root, so its processes keep
  running but are hidden from the target and become visible again if switching
  back to their owning session.
  Missing, locked, or prompt-unreadable targets leave the active session in
  place; missing IDs do not create a metadata/transcript row. Opening a missing
  target can still create its per-ID lock file through the existing session
  opener. The root registry kills its tracked child process groups when the
  REPL exits, matching the current registry's drop behavior.
- `/context` and `/ctx` estimate prompt, tool-schema, and conversation tokens
  from the active session. The display uses a bounded gauge and rough counts.
  Expanded skill and toolset tables and provider usage anchors remain open.
- `/quit` and `/exit`: `--delete` / `-d` removes the session's rows (messages,
  compactions, guard, started tool, metadata, per-route usage); any other
  argument prints the upstream notice and keeps the session open.

```sh
cargo test --locked -p hermes-cli --test slash_commands
cargo test --locked -p hermes-cli --test slash_status_model
cargo test --locked -p hermes-cli --test session_system_prompt
```

Gaps: `/resume` accepts unique prefixes for Rust IDs as well as Python local IDs.
Title prefixes remain open. It does not display the recent-session picker or accept a numbered choice,
and does not redirect a compression-lineage head to the transcript-bearing tip.
Startup and in-REPL resume both use the Rust store's current row-level history.
- `/undo [N]` and `/retry` port `cli_session_mixin.undo_last`/`retry_last` over
  `SqliteSession::rewind_user_turns` (upstream `rewind_user_turn` /
  `rewind_in_transaction`): the Nth-from-last user message and every later row get
  `messages.active = 0` (rows stay for audit; every load and count reads active rows
  only), N clamps to the oldest rewindable turn, and in the same transaction a
  `started_tools` checkpoint whose call was removed is dropped,
  `message_count`/`tool_call_count` are recounted and `rewind_count` increments. Token
  and cost totals and `session_model_usage` are real spend and stay untouched.
  `/undo` prints upstream's `undo_ok_*`/`undo_remaining` texts, `/retry` prints
  `Retrying: "..."` and sends the removed user message as a new turn; the empty-history,
  no-user-message, failure and `Invalid count` texts match `locales/en.yaml`.
  Compaction: a user turn inside the compacted prefix (`covered`) is not rewindable,
  so `/undo`/`/retry` print `... history was not changed: target user message is no
  longer in session history` (upstream's `RewindTargetUnavailableError` text) instead
  of upstream's compaction-carrier split that keeps the handoff scaffold; turns after
  the boundary rewind normally and the compaction stays valid. Gaps: no composer
  prefill (the line REPL only prints the backed-up text), no destructive-slash
  confirmation, no memory-provider `rewound` hook, file-checkpoint rollback hint or
  friction recording, no media/non-text retry check, and no user;user alternation
  repair when addressing turns.
Every other registry command prints a notice and is not sent to the
model, notably the model picker, expanded `/context all`, `/save`, `/rewind`, `/branch`,
and the rest. `/compress here [N]`, a focus topic and `--preview`
are rejected. `/usage` omits the rate-limit and account blocks, the Compressions
and Prompt cache rows and the live prompt-token figure; the compress token
estimate counts the transcript only (upstream adds the system prompt and tool
schemas). The destructive-command confirmation modal for `/new`, `/clear` and
`/undo` is not ported (the commands run directly), `/clear` prints no banner or
tip, `/help` omits the tip, multi-line and editor hint lines, and exiting prints
no `Goodbye` or resume summary. Slash output goes to stderr under `--json`.
Also not ported: the prompt_toolkit panel callback, spinner pause, input
history, and multi-line input; the prompt shows only the handler's description
(upstream also prints the raw command line); the human wait is not excluded from
the turn deadline (an interactive turn has a one-hour deadline instead).

A late approval answer typed after the timeout notice is read as the next user
turn. This is deliberate: the upstream `input()` fallback leaves its read thread
blocked and so swallows the next line, but the classic CLI uses the
prompt_toolkit panel callback, where the timed-out panel is gone and later
input becomes a normal message, which is what this port does.

`hermes --profile NAME approvals import-allowlist --source CONFIG.yaml` copies
the upstream profile's `command_allowlist` (`approval/gate.py::
_read_permanent_allowlist`) into the Rust per-profile grant store as
`command_allowlist` grants, in one transaction and idempotently. Upstream
silently ignores a malformed list; Rust rejects it and names the entry: a
non-list, a non-string item, or a blank item. A list that old `config set`
serialized as a string is recovered. Imported grants are stored and revocable
with `approvals list` and `approvals revoke command_allowlist ENTRY`. The
`terminal` tool consults them at approval time (see below).

```sh
cargo test --locked -p hermes-cli --test write_approval
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_approval_write_gate.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The fifteen differential cases compare approve versus refuse against the actual
gate for each case.

### Terminal tool (foreground and background, local backend)

`--toolset terminal --workspace DIR` (and `platform_toolsets.api_server`
listing `terminal` explicitly) expose upstream's `terminal` tool
(`tools/terminal_tool.py::TERMINAL_SCHEMA`, toolset `terminal`, `toolsets.py`).
Commands run through `bash -c` (or `sh`) with the workspace as cwd; `workdir`
must be an absolute directory inside the workspace. Evidence: upstream
`_plan_execution` argument rules (non-string command, non-positive timeout,
default 180 s, foreground cap 600 s), `terminal_tool_result.py::
finalize_foreground_result` (envelope `output`, `exit_code`, `error`,
`approval`, `exit_code_meaning`), `tools/results.py::truncate_head_tail`
(50,000 characters, 40 percent head, exact notice text), and
`terminal_backends/environment.py` (`[Command timed out after Ns]`, exit 124).
Output is ANSI-stripped and redacted line by line with the existing
read-file credential masking.

Approval follows `approval/gate.py::check_all_command_guards`: the hardline
floor blocks unconditionally (even with `HERMES_YOLO_MODE` or `approvals.mode:
off`); yolo/`off` approve; then a permanent rule or imported `command_allowlist`
entry matching the command text approves, either exactly or, when the entry
holds `*?[`, as an `fnmatchcase` glob, unless the command is compound
(`approval/floors.py::_matching_permanent_allowlist_entry` with a full port of
`_has_allowlist_shell_operator`, `_evaluates_quoted_subscript` and
`approval/detection/ansi_c.py`, in `terminal/allowlist.rs`); an allowlist match
approves the whole command, as upstream's `_allowlisted`; otherwise each finding
is approved by its pattern key or a legacy regex-derived key of
`_approval_key_aliases` (generated into `terminal/aliases.rs`), every finding
must be covered, and the scan-incomplete key is never pre-approved, with
upstream's `approval` note; otherwise a streamed gateway turn prompts through the existing
approval gate and unattended contexts resolve from `single_query_mode`,
`unattended_mode`, or `cron_mode` with upstream's BLOCKED wording. Clean
commands run without a prompt, as upstream. A call is an external effect, so
it uses the start-tool checkpoint: an interrupted command is recorded with an
unknown-effect result and never replayed.

Process handling: each command is its own process group; the group is killed
(SIGKILL via the `rustix` safe API) on timeout, on cancellation, and when a
pipe holder outlives the shell.

Background processes (`terminal/background.rs`, `terminal/process.rs`; upstream
`tools/terminal_tool_background.py`, `terminal_backends/process_registry.py`,
`tools/process_manage_tool.py`): `background: true` runs the same approval flow
as foreground (hardline floor, allowlist, prompts, unattended modes) before the
spawn, then starts the command in its own process group and returns upstream's
`{output: "Background process started", session_id: "proc_<12 hex>", pid,
exit_code: 0, error: null}` plus `approval` and the silent-background `hint`.
`timeout` above 600 s without `background` is promoted to a background process
(`promoted_from_foreground` note), as upstream. The `process_manage` tool ships
with upstream's exact schema and the actions `list`, `poll`, `log`, `wait`,
`kill`, `write`, `submit`, `close`, `handoff`, with upstream's result shapes
(`not_found`, `exited`, `timeout` with `process_running` and `timeout_note`,
`killed` with `completion_reason` and `termination_source`, `already_exited`,
`output_cut`, paged `log` with `total_lines` and `showing`), unique-prefix
session ids (`4dae` resolves `proc_4dae...`, minimum four characters), output
ANSI-stripped and redacted, `TERMINAL_TIMEOUT` (default 180) as the wait default
and cap, and the error texts `session_id is required for <action>` and
`Unknown process action: <x>. Use: ...`. Caps follow upstream: 200,000-character
rolling output buffer, 64 tracked processes (oldest finished pruned), finished
entries listed for 1,800 s after start. `kill` sends SIGTERM to the group, then
SIGKILL after one second, and reports exit code -15 as upstream. The registry
is owned by the CLI session's tool set (dropping it at exit SIGKILLs every
group still alive, including members that kept the pipes after the shell
exited). The gateway instead holds one registry for its lifetime, shared by
every request: a request's tool set gets a view scoped to its session id, which
is stamped as each process's `owner_task_id`. As upstream's
`session_action_allowed`, poll/log/wait/kill/stdin on an id owned by another
session answer the same `not_found` as a miss, `list` shows only the caller's
processes, and a caller or process with no identity is trusted. The gateway
kills every group on SIGINT/SIGTERM shutdown (tests: `gateway_tools.rs`
`background_processes_outlive_requests_and_are_scoped_to_their_session`,
`gateway_shutdown_kills_background_processes`). Stdin actions report upstream's no-stdin
errors, since background processes run with stdin on `/dev/null` and this port
has no PTY.

```sh
cargo test --locked -p hermes-cli --test terminal
cargo test --locked -p hermes-cli --bin hermes terminal
```

Gaps against the pinned upstream:

- Background gaps: `notify` and `heartbeat` are accepted but, as upstream does for
  a session that cannot receive async completions, report `notify_unsupported`
  (no notification, watch pattern or heartbeat delivery exists in this port);
  `persist_on_release` is refused because processes end with the tool set; the
  wait/poll auto-notify promotion, `acknowledge`, interrupt and steer release of a
  wait, subagent `handoff` (returns upstream's not-a-subagent error), the
  `session_scoped` list flag and task-id/session-key lineage matching (ownership
  is the gateway session id only; `/v1/runs` upstream uses a fresh session key per
  run, here the stored session id owns), the crash-recovery checkpoint
  `processes.json` (upstream re-attaches detached pids after a restart; this
  port kills every group on shutdown instead, so nothing survives to recover),
  the 7-day retained-result store, systemd scopes, and the `A && B &` rewrite
  are not ported. A restarted gateway answers `not_found` for old ids. `pty=true` falls back to pipe
  mode with a `pty_note` (no PTY), trailing-`&` auto-backgrounding still refuses
  with upstream's guidance text, and non-local backends (docker, ssh, modal, ...)
  are absent.
- No persistent cwd or environment between calls, no sudo password plumbing, no
  environment scrubbing of the child, no spill file for output beyond the capture
  window (the window keeps head and tail; omitted counts are approximate for
  multibyte text), no command-aware env-dump redaction, no failure hints or
  verification evidence, no plugin output-transform hook.
- Dangerous-command detection is a reviewed subset of `approval/detection/
  patterns.py` adapted to the regex crate (no lookaround): the hardline floor and
  the POSIX `DANGEROUS_PATTERNS`, shell `-c`/`eval` payload recursion, and
  interpreter `-c`/`-e` flags. Not ported: the Windows tier, Hermes-store and
  sqlite rules, osascript classification, NFKC and `$'..'` normalization, the
  parser budget and scan-incomplete finding, deny rules (`approvals.deny`),
  runtime self-delete and sudo-stdin floors, smart (guardian) approval, and
  quote-aware command positions (matching over-approximates, so quoted prose can
  be flagged). Session grants are keyed by pattern key; `always` answers are
  stored as `terminal` grants.
- The default `hermes-api-server` bundle does not imply `terminal` yet; list it
  explicitly. `chat` has no interactive prompt, so `chat -q` resolves flagged
  commands from `approvals.single_query_mode`.
- The conditional file-tool hints upstream appends to the description are not
  rewritten.

## Workspace file creation

`chat --toolset file --workspace PATH` advertises `write_file` for UTF-8
files. The selected profile must
authorize single-query writes with `approvals.single_query_mode: approve` or
`approvals.mode: off`. Scope refusals still apply in either mode. The tool
validates the target before approval and enters the existing external-effect
checkpoint before the first filesystem change.

The writer uses an opened parent capability, stages bytes under the reserved
`.hermes-stage` directory and verifies the staged bytes. New files publish with
a hard link that fails if the destination already exists. New Unix files begin with
owner-only permissions. A filesystem must support hard links for this writer.
A crash may leave a staging entry, which remains outside model scope.
When a parent is missing, the writer creates it one component at a time
after approval and reopens each directory without following links.
`dirs_created` indicates the parent path was ensured, as in pinned Python.
An interrupted write can leave an empty parent directory.

`tests/compare_write_file.py` compares written bytes, byte counts, verification,
and paths with pinned `write_file_tool`. The fixture CLI checks default denial,
an operator-approved creation, read-back, protected scope and no-clobber behavior.
The differential covers existing and missing parents. Lint diagnostics,
interactive approval, and tool-specific crash reconciliation remain open.

Candidate JSON, YAML, and TOML are validated before approval and filesystem
effects. The YAML check parses events, preserving custom tags and multiple
documents. The JSON check rejects nonstandard constants in new files. The
creation differential covers valid and invalid candidates in each format, and
the Rust fixture test confirms invalid content cannot create its parent directory.
Rust uses its own syntax refusal wording, and existing-file lint comparison
remains open.

Before approval, the writer also refuses the read-file unchanged status and
content dominated by consecutively numbered display lines. The write
differential compares both refusals and verifies that ordinary pipe-delimited
data is written unchanged. Rust recognizes ASCII display line numbers that fit
in a 64-bit integer, which covers the numbering its reader emits.

Approved overwrites require a current baseline from a complete read or a
successful write in the same CLI process. Read coverage combines pages of the
same file version and excludes redacted or individually truncated lines. The
writer checks file identity, modification time, and SHA-256 against that
baseline before staging and again under a workspace-parent lock immediately
before rename. Concurrent Rust writers use the same lock. External programs
can still change the path between the final check and the rename. On Unix,
replacement preserves ordinary permission bits. Windows replacement uses the
destination's readonly setting. Additional filesystem attributes remain open.

The differential exercises blind and partial refusal, completion through paging,
consecutive writes, and refusal of a redacted read. A Rust test changes the
file bytes while holding size and modification time constant and confirms the
overwrite is blocked before staging. Rust returns its own refusal wording.

Replacement preserves the existing UTF-8 BOM and converts mixed candidate
line endings to CRLF when the first 4096 bytes of the destination contain CRLF.
The reported byte count includes the retained layout. The differential checks
normalization and a candidate that supplies its own BOM. Python can sample
4096 characters for some linted formats, so boundary detection can differ for
files with multibyte text around the sample limit.

The `patch` tool supports a unique literal edit or all literal matches
in an existing workspace file. If no literal match exists, it also supports
the pinned `line_trimmed` fallback: corresponding lines compare after trimming
both ends, while replacement spans cover original lines so indentation,
trailing whitespace, and line layout are retained. Replacement indentation
is re-anchored to the matched file block. Literal matching remains first.
Ambiguous matches fail unless `replace_all` is set; overlapping fallback
spans always fail safely. Ambiguity errors use upstream's text, `Found N matches
for old_string. ... Matches:` followed by up to five `  L<line>: <snippet>` rows
(snippets stripped and cut to 80 characters) and `  ... and N more`. A plain
no-match error appends `Did you mean one of these sections?` with numbered
snippets around the lines most similar to the first line of `old_string`, plus
the visible-whitespace comparison when only indentation differs. A span located
by `block_anchor` or `context_aware` adds upstream's `Non-exact match (strategy:
...)` `note` to the result; for V4A the note is per updated file and uses
`the hunk's`. V4A no-match errors (validation and apply) carry the same hint. It shares write approval, path protections,
structured syntax validation, and atomic replacement. A patch can begin
without a model read, and carries forward overwrite authority only if
the model already knew the complete file. Patch diffs apply workspace
redaction to both sides and are capped at 100,000 bytes.

`tests/compare_patch_file.py` checks ambiguous and successful literal and
line-trimmed matches,
write baselines, invalid JSON, missing files, and output bytes against
pinned `patch_tool`. Rust also verifies diff redaction. The later patch/lint work (#209/#211) added LSP/real-linter lint results, write tracking and
document handling; V4A patches are covered in "V4A multi-file patches" below.

## V4A multi-file patches

`patch` accepts a `patch` string instead of `path`/`old_string`/`new_string`, with
upstream's shape selection (`patch_parser.patch_shape`): only non-empty values
count, a call carrying both shapes needs `mode` to break the tie, and a call
carrying neither returns the pinned shape error. The parser
(`patch_parser.py` `parse_v4a_patch`) is ported: whole-line Begin/End markers,
optional markers, CRLF tolerance, `@@ hint @@`, blank lines dropped,
`\` markers skipped, and the same parse-error text. Header paths are
collected with upstream's two header regexes (`file_tools.py` 139-140, 986-1012):
a `..` component is refused with upstream's message, and every path passes the
workspace scope and the write denylists. Binary-document extensions are refused
only for Add and Update, as upstream does. Absolute paths stay refused, as for
single-file `patch`.

Validation (`_validate_operations`) is all-or-nothing and matches upstream:
operations are simulated in order on an overlay, so a Move can feed a later
Update and a Delete can free a later Add. Update hunks use the existing
single-file chain (literal, `line_trimmed`, whitespace, escape, Unicode,
hard-wrap) and the already-applied skip; addition-only hunks check their hint
for uniqueness; Add refuses an existing file and Move refuses an existing
destination; a patch with only context lines is refused. The message prefix
`Patch validation failed (no files were modified):` and bullet format match.

Apply (`apply_v4a_operations`) runs the operations in order. Update retries a
failed hunk inside the pinned 500/2000-character window around its hint, then
skips an already-applied hunk, as `_apply_update` does. Add writes the `+` lines
joined by a line feed with no trailing newline. Output matches upstream: diffs are
joined, `files_created` and `files_deleted` list resolved paths, `files_modified`
lists every header path (both Move ends), `resolved_path` appears for exactly one
path, a Delete diff is a unified diff to `/dev/null` (or `# Deleted:`), a Move
reports `# Moved: a -> b`, and `_hint` follows `Could not find` errors. Diffs now
emit lines verbatim like `difflib` (no "No newline" marker), which also applies to
single-file patches.

Every write, delete, and move goes through the workspace capability layer. Update
and Delete require the file to still match the snapshot just read; Add uses
create-new publication so an existing file is never overwritten; Move claims the
destination with an atomic hard link and then removes the source, so it never
replaces an entry. Approval remains one checkpoint per call.

`tests/compare_patch_v4a.py` compares 29 cases (output and final file trees)
against pinned `patch_tool`, including CRLF patch text and files, overlays,
parse errors, windowed hints, and missing or occupied paths.

Deliberate or open differences:

- Upstream applies JSON/YAML/TOML syntax gates at write time, so an earlier file
  may already be changed when a later one is refused. Native checks syntax on the
  simulated result during validation and refuses the whole patch.
- Stale-edit `_warning`: `patch` (targeted and V4A, one warning per header path joined
  with ` | `) reports upstream's `file_state.check_stale` text when the file's mtime
  differs from the one seen at the last read or successful write ("was modified since
  you last read it on disk ..."), or when the last read was paginated ("partial view").
  A never-read file gets no warning, as upstream. The warning rides on failures too.
  Not ported: the sibling-subagent writer messages, the `_path_resolution_warning`
  workspace-divergence check, and the legacy `Warning: ... may be stale` text (it only
  fires when `file_state` is silent, which the single-task native state never is).
- Lint: the result carries `lint`, a map from each written header path (Add, and Update
  that changed the file) to upstream's `LintResult.to_dict()`: `{"status": "ok",
  "output": ""}` for `.json`, `.yaml`, `.yml`, `.toml` (already parsed fail-closed before
  the write). `.js`, `.ts`, `.go`, `.rs` run upstream's commands (`node --check`, `npx tsc
  --noEmit`, `go vet`, `rustfmt --check`, 30 s timeout, stderr merged, exit 124 on timeout)
  on the written file when the tool is on `PATH`; `.py` runs `ast.parse` through
  `python3`/`python`. Upstream's skipped texts apply only when the tool is absent (`{tool}
  not available`, `No linter available for .py (missing dependency)`, `No linter for {ext}
  files`), when a tool says it cannot run (`{tool} not usable: ...`), or when a project
  `tsconfig.json` is an ancestor of a `.ts` file. A failed Python lint with known pre-write
  text reports only new lines (`New lint errors introduced by this edit ...`) or the
  `Pre-existing lint errors` message. Delete and Move add no entry.
- `write_file` and the single-file `patch` results carry `lint` (one dict, as upstream's
  `WriteResult.lint` / `PatchResult.lint`). Upstream lints the path exactly as given
  (raw); the Rust linters receive the resolved absolute path, which is the file's real
  location. V4A keys its map by the shown header path, as upstream's `op.file_path`.
- Delete of a file above the read limit (16 MiB native, 50 MiB upstream) is legal, as
  upstream: validation accepts it and apply removes it without reading, reporting
  `# Deleted: path`. Move of such a file is still refused.
- #209 later added `lsp_diagnostics` and the LSP-dependent lint tiers (see reconciliation entry). Python is checked by an external interpreter rather than in process, so a host without Python reports the skip text.
  Upstream's shell-linter delta re-lints the file on disk, so a failing `.js`/`.go`/`.rs`
  check reports `Pre-existing ...` only when pre-write content was captured, which
  upstream does for in-process extensions alone (so effectively never for them).
- Deleting a file above the read limit is refused; upstream allows it without a diff.
- A Move into a missing directory fails in the apply phase with native error text
  (upstream's `mv` text differs).
- A Move header with an empty destination lets upstream's whole-text header
  regex span into the next line; native reports the parse error instead.

## Toolset scope refusals

A tool outside the active selection produces a durable, paired no-effect
result. The runtime skips approval and execution for a scope refusal and
continues with the next call in the batch. The refusal matches
`tools/deferral.py::unavailable_in_session_reason` in the pinned Python
checkout. The Todo differential compares the exact error and checks the
stored call ID and effect disposition. Provider and SQLite integration tests
cover mixed batches with blocked and permitted calls. Per-path and backend
scope, tool search, and hosted policy remain open.

## Workspace text reads

Repeated reads of the same workspace path and requested page use a bounded
process-local cache. A byte-version match returns the pinned unchanged payload
once, followed by the repeated-read refusal. An intervening non-file tool
resets the refusal counter. A changed file is read normally. The differential
compares all three results with one pinned Python task. Compaction hooks and
deduplication across equivalent page arguments remain open.

The reader reports balanced conflict markers in the visible page and advises
using a narrower range when a broad read truncates a file over 512,000 bytes.
A conflict warning takes priority when both apply. Differential cases compare
complete and partial conflict blocks and broad and narrow large-file reads.

`chat --toolset file --workspace PATH` exposes a native `read_file` tool for
UTF-8 regular files up to 16 MiB and directory listings. The host opens a directory capability for the
selected workspace and resolves relative components under that handle without
following links. The workspace must be separate from the Rust state tree.
The tool rejects path escapes, hard links, special files, and the protected
project environment filenames from the pinned read guard. It returns bounded
line-numbered pages, supports tail offsets, and emits continuation hints. A
directory path returns directories first, followed by other entries ordered by
name. It retains at most 500 rows and observes the output character budget.
The formatter escapes names that would put an entry on multiple lines.

```sh
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_read_file.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

This compares eleven complete results with `tools/file_tools.py::read_file_tool`,
covering BOM and CRLF, tail offsets, paging, empty and past-EOF reads, line
clamping, the output character budget, root and nested directories, and the
500-entry listing cap. The CLI integration test also checks
scope failures for traversal, hard links, protected files, state directory
overlap, and directory symlinks on Unix. Symlink rows show target text without
following it. #211 later ported the document/read-tracking toolchain (extraction, clipboard/missing-name
repair, read deduplication, large-file guidance); see the reconciliation entry. Remote backends
remain open.

## Workspace filename search

The file toolset exposes `search_files` with `target: files`. It discovers
regular files and directories by basename glob through the same workspace
capability as `read_file`. The traversal skips protected names and symlinks,
reports a lower bound when another match exists beyond the requested page, and
stops after the current filesystem operation when the turn is cancelled.
The page limit is 1,000 results.

`tests/compare_read_file.py` compares six additional cases with
`tools/file_tools.py::search_tool` at the pinned revision. Those cases cover
nested matches, a matched directory, no matches, explicit file roots taking
precedence over the glob, and an offset beyond the file's only result. The comparison normalizes absolute paths to workspace
relative paths and ignores discovery ordering within a complete page. Rust
tests cover continuation pages, cancellation, and excluded subtrees.

#211 later ported repeated-search warnings and modified-file ordering; see the reconciliation
entry. Ripgrep ignore rules, multi-root arguments and permission diagnostics remain open.

## Workspace regex search summaries

`search_files` supports `target: content` with `output_mode: files_only` or
`output_mode: count`. It searches regular UTF-8 workspace files with single-line
regexes and an optional filename glob. Results contain only paths and counts.
Count mode counts matching lines once per line and paginates by matching file.
The reader uses the same size, link, and workspace checks as `read_file`.

Five direct comparisons in `tests/compare_read_file.py` cover case-insensitive
patterns, per-file line counts, glob filters, missing matches, and an offset past
an explicit file. The comparison normalizes workspace paths and discovery order
and excludes upstream's completeness note for ignore rules. Rust tests cover
filtering and count-only results. #211 later ported multiline patterns and zero-match guidance; full ignore rules remain open.

Content mode returns matching lines with file paths and line numbers. It
paginates by matching line, applies the workspace redaction passes, and
clamps each snippet to 500 characters. Pages with five or more rows use the
pinned path-grouped format unless an embedded newline makes a path ambiguous.
Two direct comparisons cover a paged result with a masked credential and a
complete grouped result. The comparison normalizes workspace paths and omits
the upstream ignore verification note.

Content mode accepts `context` up to 1,000 lines before and after a match.
It merges overlapping windows within each file and applies the same workspace
redaction to matching and context rows. Pagination counts each emitted source
line once. Two additional pinned Python cases cover overlapping windows and a
page boundary inside the window.

## Raw HTTP header redaction

`read_file` masks literal credentials on raw Authorization, Proxy-Authorization,
API-key, Cookie, and Set-Cookie lines. It preserves header names, supported
variable references, the authorization scheme, and cookie prose without a
name-value pair. Redaction runs before line and page clamping so a clipped
token is never passed to the matcher as if it were complete.

The HTTP header fixture in `tests/compare_read_file.py` compares the complete
page with the pinned `read_file_tool` result. Rust tests cover case folding,
references, CRLF, cookie prose and raw API-key values. The pinned
`tests/agent/test_redact_headers.py` and `tests/agent/test_redact_header_references.py`
document the broader surface. Inline shell and JSON contexts, advanced
references, key blocks, and redaction across other outputs remain open.

## Contiguous provider keys

`read_file` replaces recognized contiguous provider keys with the pinned
non-reusable marker format. It preserves the provider label and omits the
credential body. Supported shapes include the OpenAI-style, GitHub, Slack,
Google, AWS, and GitLab families in the ported prefix table. For a token joined
to an identifier by a separator, the masker uses the pinned mixed-character
test to preserve ordinary project and configuration names.

The provider fixture in `tests/compare_read_file.py` compares the complete
page with pinned `read_file_tool`, including a prefixed token in a bearer
header. Rust tests cover distinct contiguous matches and benign names.
Overlapping matches, keys split by control characters or line breaks,
the SendGrid pattern, runtime-registered patterns, and non-prefix credential
shapes remain open.

## Private-key blocks

Workspace file reads track PEM and PGP private-key delimiters before selecting
the requested page. A block appears as one redaction marker when the page
intersects it, while line numbers and continuation offsets still refer to the
source file. Content searches exclude lines in a recognized private-key block
from matches and counts. This closes the partial-page and search gaps observed
in the pinned implementation, which does its private-key masking after
extracting output.

`tests/compare_read_file.py` compares a complete PEM block with pinned Python.
Rust tests cover partial pages, an unterminated block, and both matching-line
and count searches over a PGP block. Inline text on delimiter lines is redacted with the rest of the line. PuTTY, PGP, age and
base64-encoded PEM masks were added to `redact/text.rs` in #225 (read-tracking delimiters above
remain PEM/PGP).

## Chat model-call budget

The selected profile's `agent.max_turns` controls the number of model requests
in one Rust chat turn. Legacy root `max_turns` is used only when the nested key
is absent; an explicit `--max-turns` flag wins. Positive integers, floats
truncated toward zero, numeric strings, and the pinned unlimited spellings are
accepted. Invalid values, booleans, null, and nonpositive values resolve to
unlimited, matching `config.py::resolve_turn_limit`. When the setting is
absent, Rust retains its existing default of 32 model calls; pinned Python
defaults to unlimited. Rust currently resolves profile config for this CLI
entry point and does not bridge `HERMES_MAX_ITERATIONS`. The runtime counts
model requests; Python's broader agent loop uses the same configured cap
through its iteration accounting, which can include control-flow iterations
that do not map one-to-one to provider calls. On exhaustion Rust stops before
the next model request and leaves already persisted user input, assistant tool
intent, and tool results in session history.

## Native gateway HTTP

`hermes gateway` serves unauthenticated `GET /health` and `/v1/health`, plus
Bearer-authenticated `GET /v1/models` and `POST /v1/chat/completions`.
It requires a non-placeholder
`API_SERVER_KEY` of at least 16 characters before binding, defaults to
`127.0.0.1:8642`, and reads `API_SERVER_HOST`, `API_SERVER_PORT`,
`API_SERVER_MODEL_NAME`, and the selected profile. The advertised model follows
the pinned precedence: `API_SERVER_MODEL_NAME`, selected named profile, then
`hermes-agent`. Ctrl+C requests Axum graceful shutdown.

The chat route accepts the multi-message shape described below, authenticates
before reading model settings or opening a session, and stores the turn in
the selected profile's SQLite database. The selected profile supplies the
provider URL, mode, and model. The request's optional model label is reflected
in the response envelope. The loopback test verifies that request fields
cannot change the provider URL or enable tools and that streaming requests
receive 400. The pinned Python handler comparison checks the authenticated
response envelope and normalizes generated IDs and timestamps.

Authenticated callers can continue a stored conversation within the selected
profile through `X-Hermes-Session-Id`. The gateway validates the header,
acquires the SQLite session lease, replays stored history, and echoes the
session ID in the response. Unknown IDs return 404 before the provider call.
The loopback test checks history replay and that invalid and unknown IDs
produce no model request. The comparison checks response headers and a
second turn against the pinned Python handler.

```sh
/path/to/hermes-upstream/.venv/bin/python tests/compare_gateway_chat.py \
  --upstream /path/to/hermes-upstream --rust-binary /path/to/hermes
```

#202/#223/#236 later ported implicit/tool turns, `/v1/responses`, runs, sessions, profile prefix
and room/job surfaces; profile multiplexing and managed service lifecycle remain open.

The Anthropic differential can launch through these settings with
`--from-profile` and compares the resulting request to the pinned adapter.
Implicit provider discovery, provider-defined endpoint defaults, managed
configuration, environment interpolation, and model inference remain open.

## Gateway multi-message chat requests

`POST /v1/chat/completions` parses `messages` like the pinned
`_parse_chat_messages` and `_handle_chat_completions`. All `system` messages
join with a newline into the request's ephemeral system prompt. Rust layers it
after the selected profile SOUL.md with a blank line and strips the result, as
the pinned agent does. `developer`, `tool` and unknown roles are ignored; roles
are case sensitive. The last `user` or `assistant` message is the current turn,
even when it is an assistant message, and the rest of that sequence is client
history. Content is normalized like `_normalize_multimodal_content`: text,
`input_text` and `output_text` parts join with a newline, `null` becomes the
empty string, and scalar or object content is stringified with Python `str`.
Text is capped at 65,536 characters and part lists at 1,000 items.

Validation errors return 400 with the pinned bodies: bare `{message, type}` for
missing, non-list or empty `messages` and for no visible final user message;
and the OpenAI envelope with `param` `messages[i].content` and codes
`unsupported_content_type`, `invalid_image_url` or `invalid_content_part` for
file parts, unknown part types, bad image URLs and bad image detail. Malformed
JSON returns `Invalid JSON in request body` with null `param` and `code`. The
body is validated before the session header, as upstream does, and the body
limit is 10 MB. `stream` uses the pinned `_coerce_request_bool` rules.

With `X-Hermes-Session-Id` the stored session supplies history and the body's
history is discarded, as upstream replaces it from the store. Without the
header the gateway derives an implicit session ID (see "Gateway implicit
session IDs") and sends the client history to the model for that turn. Only the current user message and the assistant reply are
stored: the pinned agent flush stamps `conversation_history` rows as already
durable and never writes them. `_build_response_conversation_history` governs the Responses store, which #223 later ported on
the separate `/v1/responses` route.

`tests/compare_gateway_chat.py` runs 26 request shapes through the pinned
handler with agent execution replaced, and compares status, error body and the
agent's user message, history and ephemeral prompt with the Rust provider
request. `crates/cli/tests/gateway_messages.rs` covers provider requests,
stored rows and the error table.

Open gaps: image parts pass upstream validation but Rust returns 400
`unsupported_content_type` because the model adapters send text only. A non
object body or message entry returns 400 here while the pinned handler fails
with an unhandled 500. Python `str` of an object or float uses sorted keys and
Rust number formatting, so nested objects with unsorted keys and exponent
floats can differ. Oversized bodies are not compared against the pinned 413
shape. Tool role messages in the request body, per-request model routing and the
`hermes_notification_category` field remain open.

## Gateway tool calls

A gateway chat turn runs the model's tool calls server side through the same
`run_turn` loop and `Tools` dispatcher as CLI turns. `_create_agent` in
`gateway/platforms/api_server.py` enables `_get_platform_tools(config,
"api_server")`, whose default is `hermes-api-server`. Rust implements the
`todo` and `file` toolsets of that bundle: the file tools (`read_file`,
`search_files`, `write_file`, `patch`) use the gateway process's working
directory as their workspace, as upstream's file tools do. An explicit
`platform_toolsets.api_server` list in the profile selects `todo`, `file` or a
composite (`hermes-api-server`, `hermes`, `hermes-cli`); an empty list sends no
tools. A working directory that overlaps the profile state cannot be a
workspace, so only `todo` stays available. The `web` toolset is offered for an
explicit `web` entry, and in the default bundle only when `FIRECRAWL_API_KEY` or
`FIRECRAWL_API_URL` is set (upstream's `check_fn`). Other bundle tools (browser,
skills and the rest) are not ported.

The turn budget is `agent.max_turns` from the profile (legacy root key as for
the CLI) and is unlimited when absent, as `_current_max_iterations` is
upstream; the CLI's default of 32 does not apply to the gateway. A turn is
bounded by 600 seconds. Budget exhaustion and tool-loop errors return the
existing 502 `model_error` (buffered) or an `error` finish chunk (SSE). Pinned
Python returns 502 `agent_incomplete` or a 200 with `finish_reason` `length`
and `hermes` extras; that shape remains open.

Persistence uses the CLI boundaries: the user row, the assistant tool intent
before execution, each tool result as it completes and the final assistant
reply. Buffered responses return only the final text. Streams carry text
deltas from every model round plus `event: hermes.tool.progress` frames
(`tool`, `emoji`, `label`, `toolCallId`, `status` running then completed),
matching `_on_tool_start` and `_on_tool_complete`; underscore tools and
completions without a start are dropped. Labels follow `build_tool_preview`
for the five implemented tools. `tests/compare_gateway_chat.py` drives the
pinned handler's callbacks for seven calls and compares the Rust stream.

Approvals follow upstream's gate (`approval/gate.py::_run_approval_gate`,
`_presence`). `HERMES_YOLO_MODE` or `approvals.mode: off` approve first. On a
streamed `POST /v1/chat/completions`, upstream registers the completion ID as a
run (`_register_stream_approval`) and a tool call that needs approval emits
`event: approval.request` with the flagged action (`command`, `description`,
`pattern_key(s)`, `allow_session`, `allow_permanent`), `request_id`, `timeout_s`,
the run envelope (`event`, `run_id` = the `chatcmpl-` completion ID, `timestamp`,
`session_id`) and `choices` (`once`, `session`, `always`, `deny`; fewer when the
scope is narrower, `_approval_event_choices`). The client answers with
`POST /v1/runs/{run_id}/approval` and a bearer key (`_handle_run_approval`).
Body: `choice` (`once`, `session`, `always`, `deny`; `approve`, `approved` and
`allow` mean `once`; case and surrounding space ignored) and an optional
`request_id`. Success is `{"object": "hermes.run.approval_response", "run_id",
"choice", "request_id"?, "resolved": 1}`. Errors use the OpenAI envelope
(`message`, `type`, `param`, `code`): 401 on a bad key, 404 `run_not_found` for
a run the key's scope does not own, 400 `Invalid JSON`, 400
`invalid_approval_request` (blank, non-string or over 256 characters),
400 `invalid_approval_choice`, 409 `approval_not_active` once the stream ended
and 409 `approval_not_pending` when nothing (or a different `request_id`) is
pending. A `once` answer runs the call, `session` caches the tool and rule for
the rest of that completion only (upstream keys it by completion ID, never the
shared session), `always` also stores a permanent profile grant (listed by
`hermes approvals list`), `deny` and silence refuse. The wait lasts
`approvals.timeout` (default 300 seconds) and expiry refuses the call; the
prompt is withdrawn if the client disconnects. Answers are bound to the run
and its auth scope (profile and API key digest), and to the pending
`request_id` when given.

A buffered request, or a stream that cannot be answered, registers no notifier;
upstream then treats `api_server` as an unattended platform and resolves from
`approvals.unattended_mode` (`approve` or the default `deny`) instead of
prompting. Rust follows this and no longer reads `single_query_mode` on the
gateway, which belongs to `chat -q`. A refused call tells the model the "no
approval channel is available" error and the turn continues. Upstream does not
gate ordinary file writes, so Rust is stricter: its prompt covers workspace
`write_file` and `patch`, with the rule `path:<path>` (or a digest of a V4A
patch) as the session and permanent grant identity. The prompt shows only the
path, never file content. Rust words its own refusals and 401 body.

### `/v1/runs` lifecycle

`POST /v1/runs`, `GET /v1/runs/{id}`, `GET /v1/runs/{id}/events` and
`POST /v1/runs/{id}/stop` follow `gateway/platforms/api_server_runs.py`
(`_handle_runs`, `_handle_get_run`, `_handle_run_events`, `_handle_stop_run`)
with the same bearer auth and a run owned by the key and profile scope that
started it (404 `run_not_found` otherwise). Create answers 202
`{"run_id": "run_<hex>", "status": "started", "replayed": false}` and runs the
turn in the background. It validates the `X-Hermes-Session-Key` header, JSON
body (400 `Invalid JSON`), `Idempotency-Key` (1-255 visible ASCII, 400
`invalid_idempotency_key`), `input` (string or message list; 400 `Missing
'input' field` / `No user message found in input`), `author` (400
`invalid_author`), `conversation_history` and `instructions`. A repeated key
with the same body replays the run (202, `replayed: true`,
`Idempotency-Replayed: true`); a different body is 409
`idempotency_key_conflict`. Session is the body `session_id` (resumed if
stored, created if not) or the run ID.

Status is a `hermes.run` record (`run_id`, `status`, `created_at`,
`updated_at`, `session_id`, `model`, `last_event`, then `output`, `usage`,
`completed`, `partial`, `interrupted` or `error` once settled). Statuses are
`queued`, `running`, `waiting_for_approval` (with the `approval` event),
`stopping`, `completed`, `failed` and `cancelled`. Events are SSE frames
`id: <seq>` plus a JSON `data:` carrying `event`, `run_id`, `timestamp` and
`seq`: `message.delta`, `tool.started`, `tool.completed`, `approval.request`,
`approval.responded`, and `run.completed`, `run.failed` or `run.cancelled`,
bracketed by `: open` and `: stream closed` comments. Resume with
`Last-Event-ID` or `?last_seq=`; a cursor older than the 1000-event backlog
gets `replay.truncated`. Stop returns `{"run_id", "status": "stopping"}` and
cancels the turn (including a pending approval), or the settled record.

`POST /v1/runs/{id}/steer` follows `_handle_steer_run`: 404 `run_not_found`,
then 409 `run_not_accepting_steer` unless the status is `running` (queued,
`waiting_for_approval`, `stopping` and settled runs refuse before the body is
read), then 400 for an invalid body (`Invalid JSON in request body`, `Request
body must be a JSON object`) or 400 `invalid_steer_input` when the first
truthy of `input`, `message`, `text` flattens (text parts, as chat content) to
nothing. It answers `{"object": "hermes.run.steer", "run_id", "accepted":
true}`, sets `last_event` to `run.steered` and publishes `run.steered` with
`accepted: true`. The runtime (`hermes_runtime::SteerQueue`,
`run_turn_steered`) drains the queue after each completed tool batch and
stores the text as its own user message after the tool results, wrapped in
upstream's `[OUT-OF-BAND USER MESSAGE ...]` marker (`steer_user_row`), so a
cancel before the drain loses nothing durable. Steers queued after the last
batch ride as `pending_steer` (newline-joined) on the terminal event and status.
The runtime also drains before each model call (upstream `turn_iteration_prep`
pre-API-call drain, after compaction): only when the transcript tail is a tool
result, the row goes right after it; otherwise (no tool result yet, e.g. a
no-tool turn) the text stays queued and is handed back as `pending_steer`, as
upstream requeues. The drained text is restored if the durable write fails or
the turn is cancelled mid-write. Upstream exposes steer only on `/v1/runs` (not
chat completions or Responses), so there is no further surface to port.
`/clarify` and `/resolve-unknown` need upstream's session authority
(`respond_run`, `resolve_unknown_run` answer `not_found` without one), so an
owned run gets 409 `{"error": {"message": "not_found", "code": "not_found"}}`
(clarify validates a JSON object body first; resolve-unknown ignores the body);
there is no Rust clarify tool to answer.

Durable store (`api_server_run_idempotency.py`, `_durable_run_status`):
a run admitted with an `Idempotency-Key` is reserved in `run_idempotency` in
the profile's `sessions.sqlite3` (unique `(scope, key)` inside `BEGIN
IMMEDIATE`; fingerprint, run ID, public status JSON, owner pid and start-time
fingerprint). Status writes happen on a status change, a terminal status, or
a change to `output`, `error`, `usage`, `pending_steer` or `session_id`, as
`_set_run_status`, on one writer thread. A lookup precedes the concurrency
check and a replay resolves even at the cap; a replay answers 202 with the
run's current status (loaded from the store when this process does not hold
it). Terminal rows older than 24 hours (`RETENTION_SECONDS`) are pruned at
the next lookup or reserve; unfinished rows never are. After a restart,
status, stop, steer and replay load the record; a non-terminal run whose
owner pid is gone, or has a different start time, becomes `interrupted` with
`error` "The gateway restarted before this run settled." and `last_event`
`run.interrupted`, persisted. Graceful shutdown (SIGINT) marks unfinished
runs `interrupted` with "Gateway shutdown interrupted the run." (event
`run.interrupted`) and flushes before exit. The event backlog stays in memory
and bounded at 1000 as upstream, so a restored run's `/events` is 404, as
upstream. Rust differs in: the owner start time is `ps -o lstart=` text, not an
integer; runs without a key are not persisted (as upstream); an unreadable
store fails startup rather than falling back to process memory (503
`store_unavailable` if it fails mid-run); the one-hour in-memory key TTL is
gone; room-grant `retention_until` and `acknowledged_at` are not ported.

Admission is capped by `gateway.api_server.max_concurrent_runs` (default 10,
`0` disables, negatives read as `0`, unreadable config keeps the default). A
new run past the cap is 429 with `Retry-After: 1` and `{"error": {"message":
"Too many concurrent runs (max N)", "type": "rate_limit_error", "param": null,
"code": "rate_limit_exceeded"}}`; an idempotent replay or conflict resolves
first, as upstream. `queued`, `running`, `waiting_for_approval` and `stopping`
runs hold a slot. `tool.completed` carries `error` from the JSON shape of the
result (`user_summary`, terminal `exit_code`, `error`/`message` with
`success: false`) and a `preview` of the result, secret-redacted line by line
before it is cut to 500 characters with a trailing `...`. A prepare failure
reports its redacted error chain; a model failure keeps the generic `The
configured model request failed`; a spent model-call budget or an empty
response fails with `turn_exit_reason` (`max_iterations_reached(N/N)`,
`empty_response_exhausted`) and no `error`, as upstream's non-finished results.
A completed run carries `runtime` (`provider`, `model`, `route_source`, and
`requested` when the body named a model).

Open gaps: runs are in memory for this process only (no durable idempotency
store, no `interrupted` restart recovery); the cap counts runs only, not chat
and responses turns that upstream counts as agent work; session-authority
`/clarify` and `/resolve-unknown`, `resolve_all`, room grants, `previous_response_id` chains,
model routing and request model overrides (a body `model` is echoed, not used),
the runtime `provider` (always empty) and `model_routes` sources,
`turn_exit_reason` values other than the two above, `message.interim`,
`reasoning.available` and subagent events, the `tool.completed` failure
detection for non-JSON failure markers and the redactor's non-line patterns,
multimodal `input` parts, and the Responses and session-chat approval
surfaces. `conversation_history` roles other than `user` and `assistant` are
dropped. Serialized JSON keys are alphabetical, not upstream's insertion order.

`crates/cli/tests/gateway_tools.rs` covers a tool call followed by text in
Chat Completions, Anthropic Messages and Responses (buffered), a streamed
Chat Completions turn, approval settings, streamed prompts answered once,
for the session, always, denied and timed out, answer authentication, validation
and request binding, the budget and toolset selection.
`crates/cli/tests/gateway_runs.rs` covers run create, status, event replay and
resume, approval park and resume, stop, steer delivery and refusals,
clarify and resolve-unknown refusals, idempotency, validation, the
concurrency cap, tool result previews and error flags, runtime, and exit reasons.
`tests/compare_gateway_chat.py` also stages a pending approval in the pinned
`_handle_run_approval` and compares status and body of twelve answers
(unknown run, bad JSON, bad choice, bad or other request ID, alias, ended run)
with Rust's.

Open gaps: progress events for
blocked or unknown tools (upstream emits running then completed for a call
the approval layer refuses); previews for tools beyond the five implemented
and the `display` settings; `platform_toolsets` composite and default-off
resolution beyond the names above; MCP and plugin toolsets; the
`tool_progress_events: false` opt-out; terminal working directory
configuration.

## Gateway implicit session IDs

Without `X-Hermes-Session-Id`, `_handle_chat_completions` calls
`_derive_chat_session_id` (`gateway/platforms/api_server.py`): the ID is
`api-` plus the first 16 hex digits of SHA-256 over the UTF-8 text
`<system prompt or empty>\n<first user message>`. The system prompt is the
newline-joined `system` messages and the first user message is the first
`user` entry of the conversation (empty when only assistant messages exist),
both after content normalization. The profile persona is not part of the seed.
The `/p/<profile>/` namespace prefix does not exist in Rust. The ID is returned
in `X-Hermes-Session-Id` for buffered and streamed responses.

An existing derived session is resumed and a missing one is created. The
history sent to the model is the client's body history only, as upstream passes
`conversation_history` from the body and loads the store only for an explicit
header; rows already stored are not shown to the model. The turn appends its
user and assistant rows to the session. A failed turn keeps its user row, and
the retry with the same opening appends the user row again before the reply:
the pinned chat route does not call `adopt_unanswered_turn`, which only the
`/v1/runs` retry lane uses. An explicit header wins over the fingerprint and
still needs a stored session (404 otherwise).

`tests/compare_gateway_chat.py` checks derived IDs for eight system/first-user
pairs (including newlines and non-ASCII text) and for every header-less
multi-message case against the pinned Python. Native tests are in
`crates/cli/tests/gateway_implicit.rs`.

Open gaps: the session authority generation lookup (`_implicit_chat_session`
for deleted sessions) and `/p/<profile>/` seed namespacing. `chatcmpl-` completion IDs still embed
the session ID rather than a random token.

## Gateway idempotency keys and session keys

`_handle_chat_completions` runs a buffered turn through `_run_idempotent`
(`gateway/platforms/api_server_openai_routes.py`) and the module-level
`_IdempotencyCache` (`gateway/platforms/api_server.py`, `_idem_cache`). Rust
keeps the same semantics in `crates/gateway/src/api_server/idempotency.rs`:

- The cache lives in memory in the gateway process (nothing is persisted) and
  holds at most 1000 entries for 300 seconds. Expired entries go first, then the
  entry whose key was first inserted; overwriting a key keeps its position.
- The cache key is `sha256(profile or "default", API key)`, the route
  `chat_completions` and the raw `Idempotency-Key` value (first header, not
  stripped; an empty value means no key), so keys never replay across API keys
  or profiles.
- The fingerprint hashes `model`, `provider`, `model_options`, `messages`,
  `tools`, `tool_choice`, `stream` and `hermes_notification_category`; other
  fields and headers (including both session headers) are ignored.
- A matching fingerprint replays the stored turn with a 200 and a fresh
  response `created`; a different body under the same key is not a conflict,
  it runs and replaces the entry. Concurrent duplicates with the same key and
  fingerprint share one run that a disconnecting client does not cancel.
  Failed runs are not cached. Streamed requests return before the cache and
  neither read nor write it.
- `X-Hermes-Session-Key` is stripped, empty means absent, more than 256
  characters is 400 `Session key too long`, and it is checked before
  `X-Hermes-Session-Id`. It is echoed in `X-Hermes-Session-Key` on buffered
  (including replayed) and streamed 200 responses. It does not change the
  session ID, implicit or explicit.

`tests/compare_gateway_chat.py` runs the pinned adapter with the real
`_run_idempotent` and compares statuses, error bodies, model call counts,
session headers and replayed text for replay, other bodies, absent and empty
keys, concurrent duplicates and the session key cases. Native tests are
`crates/cli/tests/gateway_idempotency.rs` and the cache unit tests.

Open gaps: upstream scopes long-term memory and per-request routing by the
session key, which Rust does not have, so it is only validated and echoed. The
upstream 403 for a missing API key cannot occur because the Rust gateway
requires one. Upstream also echoes the key on its 502 incomplete-run body.
Rust model failures stay 502 `model_error` and do not echo it, where upstream
turns an exception into a 500. The fingerprint hashes
canonical JSON, so reordered keys inside `messages` replay in Rust but are a new
run upstream, which hashes `repr` of the Python dict. The durable
`/v1/runs` and `/v1/responses` idempotency records, and the session authority
bypass, are not ported. `/p/<profile>/` mirrors and room grant scopes do not
exist in Rust.

## Provider token usage

Completed buffered Chat Completions, Anthropic Messages, and OpenAI Responses
calls emit a JSON `usage` runtime event with uncached `input_tokens` and
`output_tokens`. Usage events also include `cache_read_tokens` and
`cache_write_tokens` from the provider's usage fields. Chat Completions and
Responses subtract those counts from the supplied input count. Anthropic
supplies the uncached input count directly. These events leave plain CLI
output and stored transcripts unchanged.

Successful streams also emit normalized usage when their providers supply it.
Chat Completions can report usage in a frame with no choices. Anthropic
merges the message-start counters with the top-level `message_delta.usage`
counters and waits for `message_stop`. Responses reads usage from the
successful terminal response. Failed streams emit no usage event.

The adapters compare counter normalization with the pinned Python
`agent.usage_pricing.normalize_usage`, including integer strings, fractional
counters, missing or invalid counters, and cached input. Rust caps counters
at `u64::MAX`. The script exercises buffered and streamed replies.

### Durable usage accounting and pricing

After each completed model call the runtime adds the call's counters to the
session row in the profile's `sessions.sqlite3` (`session_metadata`, the table
that also holds imported lineage): input, output, cache-read, cache-write and
reasoning tokens, `estimated_cost_usd`, `api_call_count`, and the route columns
`model`, `billing_provider`, `billing_base_url`, `billing_mode`, `cost_status`,
`cost_source` and `pricing_version`. The statement follows upstream's
incremental `update_token_counts`: counters and estimated cost add to the stored
totals (NULL counts as zero, so imported sessions keep counting), status, source
and version overwrite when given, route columns fill only while empty, and the
first accounted call of a session with no recorded API calls replaces the
requested route. Resuming a session keeps adding to the same row. A call that
reports no usage records nothing, and a failed accounting write never fails the
turn (upstream queues and swallows these too). Usage events add
`reasoning_tokens` (read from `output_tokens_details`, `completion_tokens_details`
or `thinking_tokens`; part of output, never priced twice) and
`cache_write_1h_tokens` (Anthropic `cache_creation.ephemeral_1h_input_tokens`)
only when non-zero.

`session_model_usage` ports upstream's table (primary key session, model,
provider, base URL, billing mode, task) and `_record_model_usage`: every
incremental update also adds its delta to the row of the route active for that
call, so a mid-session model switch is split correctly while the session row
keeps its first route. A missing route falls back to the session row for main
rows (`task` empty); auxiliary rows never inherit it and stay `unknown`/empty.
Pinned upstream sends the gateway through the same per-call incremental
`update_token_counts` as the CLI (no pinned main-loop caller passes
`absolute=True`; only the worker `usage.main` payload can), so the native gateway
now forwards `record_usage` through its client-history wrapper and persists the
same row; `SqliteSession::set_usage_absolute` ports the absolute variant (sets
counters, cost and call count, skips the breakdown) for callers that need it.
Compaction summary calls report their provider usage and are recorded with
`record_auxiliary_usage` under task `compression` (breakdown only, session
counters untouched, as upstream's aux accounting). A summary that fails (for
example truncated) records nothing, unlike upstream, which records at response
validation. Covered by `crates/sqlite/tests/usage_accounting.rs`, a runtime
compaction test, and `crates/cli/tests/gateway_usage.rs`.

Pricing ports `estimate_usage_cost` over a bundled subset of the official-docs
snapshot: Anthropic, OpenAI (GPT-5.6 and the older table), DeepSeek and Google
Gemini rows with exact integer-thousandth arithmetic, Anthropic dotted and
`anthropic/` model normalization, whole-request context tiers for Gemini Pro,
1-hour cache writes at 2x input, a missing rate with tokens as `unknown`, and
`openai-codex` as `included`. The Rust CLI has no provider setting, so the
provider is inferred from the endpoint host (or an `anthropic/`, `openai/`,
`google/` model prefix); a look-alike host prices as `unknown`. Unit tests cover
rates, tiers, normalization and host inference, and
`crates/sqlite/tests/usage_accounting.rs` covers accumulation across tool-loop
calls, turns and resume, unpriced routes, and imported rows. Open: GPT-6
tiers and Ultrafast/priority/fast service tiers, Bedrock, Fireworks and
MiniMax rows, OpenRouter/Nous/models.dev/endpoint catalogs, the 30m/12h
OpenAI cache write tiers, actual cost, auxiliary usage for tasks other than
compaction, the v20 seed of `session_model_usage` from older session aggregates,
and any CLI display of cost; there is no
differential script against `update_token_counts` yet.

```sh
/path/to/hermes-upstream/.venv/bin/python tests/provider_usage_differential.py \
  /path/to/hermes --upstream /path/to/hermes-upstream
```

## Gateway chat SSE

Authenticated text chat streams through configured Chat Completions, Anthropic
Messages, and generic Responses providers.
The gateway emits the assistant role, text deltas, terminal chunk, and
`[DONE]`, preserving the session header. The bounded event channel applies
backpressure. A disconnect cancels the turn and bounds task cleanup. Loopback
tests cover failure and same-session recovery. The pinned gateway comparison
checks frame ordering, chunk shape, and session continuation. Buffered responses and successful SSE terminal chunks report provider usage.
Prompt totals include cached input. The pinned gateway comparison checks nonzero
usage in both envelopes and compares all three native provider modes.
Structured status events remain open.

## Fresh gateway request history

A gateway chat request without `X-Hermes-Session-Id` opens a new session and
saves the user message before the provider call, as pinned Python does. A
success appends the assistant reply, giving [user, assistant] with the plain
text `APIServerAdapter._build_response_conversation_history` stores for an
empty prior history. A provider error or a truncated or invalid stream
(Chat Completions, Anthropic Messages, Responses) keeps the user message and
stores no partial reply, matching Python's unanswered-tail behavior. No Rust
change was needed: the earlier implementation already matched. Native tests
cover buffered and all three streamed modes, failure then success, and the
pinned comparison checks persisted roles and content.

Fresh requests now derive their session ID as described under "Gateway
implicit session IDs", so a retry resumes the failed turn's session instead of
opening a new one.

## Imported session lineage

Single and batch Python snapshot imports store parent session IDs and start
and end timestamps in the same transaction as messages. Imports also preserve
the Python session source label, title, model, end reason, and the input,
output, cache-read, cache-write, and reasoning token counters. Older schemas can
omit these columns, and the destination table gains missing columns inside the
import transaction. The pinned session-import comparison covers exact IDs,
lineage, timestamp, title, model, end-reason, and counter preservation, and
rollback.

Python session `model_config` is preserved as validated JSON object text in
profile metadata. An absent column or NULL remains optional. It is available
for migration fidelity without reconfiguring the active Rust model.

Imports also carry `estimated_cost_usd`, `actual_cost_usd`,
`cost_status`, `cost_source`, `pricing_version`, `billing_provider`,
`billing_base_url`, `billing_mode` and `api_call_count` into the same columns
the durable usage accounting writes, so later calls keep adding to imported
totals. They also carry `cwd`, `git_branch`, `git_repo_root`, `user_id`,
`session_key`, `chat_id`, `chat_type`, `thread_id`, `display_name` and
`origin_json`, and store `message_count` and `tool_call_count` derived from the
imported messages as upstream's import does. Live appends keep both counters
current inside the append transaction, as upstream's `_bump_session_counters`
does: each message adds one to `message_count` and each assistant tool call adds
one to `tool_call_count`. A session with no metadata row gets one stamped with
`started_at`; NULL counters are recounted from the stored messages.
`last_activity_at` heartbeats are not ported. Missing source columns stay NULL;
a wrongly typed value (non-text, negative count, non-finite cost, invalid
`origin_json`) rejects the whole import with an error naming the session and
column. The `system_prompt` column is imported as stored, so a resumed imported
session sends its original Python prompt (see Built-in persistent memory). Model
config is preserved; #219 later imported activity/compression state plus WAL snapshots and
protocol sidecars (see reconciliation). Multimodal content, Bedrock issuer stamps and remaining
columns/sidecars remain open.

Imports also store each message's timestamp, token count, finish reason,
reasoning, reasoning content, and reasoning details in nullable columns on the
Rust `messages` table, added in place to older destination tables. Absent
columns or NULL values stay NULL. A non-numeric timestamp, a negative or
non-integer token count, a non-text finish reason or reasoning field, or
reasoning details that are not valid JSON rejects the whole import with an
error naming the row and field, and nothing is written. The preserved values
are stored beside the message payload. The optional `codex_reasoning_items`
column is imported the same way (it must hold a JSON array).

Imported assistant turns carry one private `hermes.imported_reasoning` item
(the three text/JSON columns) plus the stored Responses reasoning items in the
existing `reasoning` list, and each adapter replays what its wire reads, as
upstream does at the pinned commit. Chat Completions follows
`reasoning_replay_route` / `apply_reasoning_content_policy`, keyed on the
endpoint host and model (the provider id is not known to the adapter): strict
hosts (Mistral, Groq, Cerebras, SambaNova) get no reasoning key; Fireworks gets
`reasoning_content`; OpenRouter-style gateways get `reasoning_content`,
`reasoning` and `reasoning_details`; Novita/MiniMax-style vendors get
`reasoning_content` plus details; local, LAN and Ollama/Upstage hosts get
`reasoning_content` and `reasoning`; other hosts get `reasoning_content` only.
A non-blank `reasoning_content` wins over `reasoning`, private
`*.native_assistant` details are filtered, and must-echo routes (Kimi, DeepSeek,
MiMo hosts or models) pad a missing value with a single space on every
assistant turn unless the route is strict. Messages replays the
`thinking`/`redacted_thinking` entries of `reasoning_details` before the turn's
text and tool calls, else (must-echo routes) a thinking block built from
`reasoning_content` with the legacy pad, then applies
`_manage_thinking_signatures` per route: Kimi as-is, DeepSeek unsigned only,
native Anthropic and MiniMax signed blocks (unsigned readable thinking demoted
to text; history before the in-flight tool loop kept only for models that
preserve prior thinking), and unknown relays strip all thinking. Responses
replays the encrypted items from `codex_reasoning_items` exactly as live
captured items and ignores the text columns. Tests:
`crates/cli/tests/import_reasoning_replay.rs` (import, resume and assert the
outgoing body per adapter), unit tests in
`crates/cli/src/model/reasoning_replay.rs`, and the sqlite import tests. Open:
provider-id-keyed routes and runtime field-rejection learning, `model.reasoning_echo`
opt-in, the imported `anthropic_content_blocks` and `codex_message_items` sidecars (live Anthropic turns now store and replay `anthropic_content_blocks`), Bedrock
and Vertex/Azure platform endpoints, Gemini and profile-declared carriers,
Bedrock issuer stamps, rejected-signature suppression, and `reasoning_details`
string sanitization.

## Read-only cron listing

`hermes cron list` reads the selected profile’s cron store. The pinned
comparison verifies effective pause state, labels, and disabled-job filtering
with `--all`. Rust also supports JSON output and refuses linked cron paths.
Write commands, execution history and incidents are covered in "Cron job management" below; delivery remains open.

## Horizontal whitespace patch matching

After literal and line-trimmed matching, the patch tool can match spaces and
tabs as a single run. It maps matches back to original byte spans and preserves
file indentation where the pinned matcher re-anchors it. The Rust implementation
uses a forward scan and checks the output size before allocation. The pinned
patch comparison covers whitespace runs, indentation, and unchanged bytes.

## Escape-normalized patch matching

The patch tool can match literal newline, tab, and carriage-return escapes
against actual control characters after earlier strategies miss. It refuses
ewline-break drift and only normalizes replacement tab or carriage return
escapes when the anchor and matched text support it. The pinned comparison
checks unchanged bytes after refusal and accepted tab and carriage-return
edits. Quote and backslash drift guards and pre-match autocorrection remain open.

## Already-applied patch recovery

After a fuzzy-match failure, the patch tool reports a no-op if the file already
contains the exact replacement text of sufficient length and the old text is
absent. The pinned comparison covers ambiguity and misses, unchanged file
bytes, and continued refusal of a blind overwrite. Size errors remain errors.

## Profile details

`hermes profile show NAME` displays the resolved profile name, path, model,
and regular-file presence for `.env` and `SOUL.md`. It does not open those
two files. The pinned comparison checks the shared output fields. Provider
labels, service status, skills, aliases, and distributions remain open.

## Setup dump

`hermes dump` prints a copy-pasteable support summary: package version and target, profile
name and home, model/provider, the effective terminal backend with a `TERMINAL_ENV` override
note, API-key presence for the upstream catalog (optionally redacted prefixes with
`--show-keys`), toolsets, MCP-server count, memory provider, configured platforms, cron job
counts, skill counts and non-default config overrides. Evidence:
`dump_cli::{dump_reports_the_supported_setup_fields_without_secrets,
show_keys_masks_credentials}` and `dump_cmd` unit tests. Upstream source:
`hermes_cli/dump.py::run_dump` at the pinned commit. Gateway state comes from the
fingerprinted pid file, then a port probe. #217 added git provenance, credential-pool key
detection, shell-only `.env` warnings, gateway process status and discovered plugin
versions/sources (`dump_cli.rs`); Python/openai SDK versions and redacted fallback-provider
projections remain open.

## Shell completion

`hermes completion bash|zsh|fish` walks the live clap parser and prints an upstream-style
completion script: top-level subcommands, each subcommand's subcommands or flags, and
profile-name completion after `-p`/`--profile` and for profile actions that take a positional
name. Evidence: `completion::tests::{bash_contains_the_completion_function_and_register,
bash_syntax_is_valid, profile_actions_complete_profile_names, top_level_commands_and_subcommands_appear}`
(`bash_syntax_is_valid` runs `bash -n`). Upstream source: `hermes_cli/completion.py` and
`hermes_cli/subcommands/completion.py` at the pinned commit. Open gap: the profile directory
is the upstream `~/.hermes/profiles` default, not the selected Rust state directory.

## Provider registry breadth

The built-in provider registry now carries the upstream chat-completions-compatible
plugins in addition to `openai` (legacy alias of `openrouter`), `anthropic` and
`openrouter`: DeepSeek, Fireworks, NVIDIA, Hugging Face, Ollama Cloud, Alibaba
(international and China), Z.AI, MiniMax (global and China), Xiaomi, Novita,
DeepInfra, GMI, StepFun, Upstage, Arcee, Nebius Token Factory, Vercel AI Gateway,
Nous, Qwen OAuth, KiloCode, OpenCode Zen/Go and xAI. Each entry records the
upstream plugin's name, aliases, endpoint, primary credential variable and
base-URL override where declared. `--provider` routes resolve names and aliases
through the registry, and the endpoint host selects the wire mode (xAI is
Responses; MiniMax's `/anthropic` endpoint is Messages). Evidence:
`registry::tests::{builtin_profiles_have_unique_names_and_routable_aliases,
provider_hosts_select_the_upstream_wire_mode}`. Upstream sources:
`plugins/model-providers/*/__init__.py` at the pinned commit. #204 added the
offline provider catalogs, default auxiliary models, model normalization,
capability/context-length tables and picker/merge tables (`crates/providers/src/{catalog,catalog_data,aux_models,capabilities,context_lengths,provider_data,model_normalize}.rs`;
`providers/tests/provider_catalog.rs`). #231 added the DeepSeek/LM Studio/TokenHub
and profile-declared request quirks and request traces (`provider_request_quirks.rs`).
Open gaps: live catalog fetches/disk caches, native Vertex/Bedrock/Azure adapters,
dynamic provider plugin profiles/callbacks, Router disk mirror/background warmer,
provider-derived runtime base URLs, provider `default_max_tokens`/`fixed_temperature`
and user `model.default_headers` on auxiliary routes.

## Profile configuration CLI

`hermes config path`, `env-path`, `get`, `set`, `unset`, `show`, `edit` and `check`
read and edit the selected profile. `get` merges the bundled upstream
`DEFAULT_CONFIG` (generated from the pinned `hermes_cli/config_defaults.py`)
with the raw `config.yaml`, navigates escaped-dot and greedy literal dotted
paths, and masks credential-shaped values unless `--raw` or
`security.redact_secrets: false`; credential-shaped environment names read the
profile `.env` before the process environment. `set` coerces scalar words,
integers, floats, list/mapping literals and multi-line YAML, refuses malformed
or shape-mismatched values, redirects bare `model` to `model.default`, and
replaces a whole mapping section only with `--force`. The text writer edits the
addressed block lines so comments and top-level key order survive, then
re-parses and verifies the effective value before replacing the file.
Credential-shaped keys write the profile `.env` instead, preserving its comments, quoting
values that carry `#`, and refusing upstream's writer denylist (`_ENV_VAR_NAME_DENYLIST` plus
the `LD_`/`DYLD_`/`GIT_CONFIG_` prefixes). The text writer handles non-ASCII keys, values and
comments, and a test requires the bundled defaults to agree with the typed config schema on
every typed leaf.
`unset` removes the addressed leaf and its nested block. `check` reports missing
optional environment variables and schema keys. `migrate` fills missing
`DEFAULT_CONFIG` keys with their defaults, preserves comments, stamps the latest
`_config_version`, reports missing optional environment variables and refuses a file written by
a newer build. Upstream sources:
`hermes_cli/subcommands/config.py`, `hermes_cli/config.py` (`config_command`,
`get_config_value`, `set_config_value`, `unset_config_value`, `_split_key_path`,
`_get_nested`, `_set_nested`, `_unset_nested`, `_coerce_config_set_value`),
`hermes_cli/config_show.py`, `hermes_cli/config_set_scalars.py` and
`hermes_cli/config_defaults.py`. Evidence: `document` unit tests (including
`bundled_defaults_agree_with_the_typed_schema` and
`non_ascii_keys_values_and_comments_are_edited_in_place`), `config_cmd` unit tests and
`config_cli::{paths_and_defaults_are_reported,
set_get_and_unset_nested_keys_preserve_comments,
structured_literals_and_json_output_round_trip, credentials_are_masked_unless_raw,
environment_settings_route_to_the_profile_env_file,
bare_model_redirects_and_sections_need_force,
check_lists_missing_optional_env_and_schema_keys, managed_scope_pins_config_and_env_and_refuses_writes,
config_set_stores_secret_references_in_env_for_credential_paths,
terminal_config_set_syncs_and_unset_clears_env_bridge, config_show_matches_upstream_section_order_and_labels}`.
#224 ported per-version migrations (v12 floor through step 56), retired-key
removal, managed-scope config/.env pins, secret-reference writes, `${VAR}`
lookup/expansion, check diagnostics, terminal env bridges, live-gateway
notifications, scalar-as-one-item list slots, fresh-file edit bootstrap and
config-show section order. Open gaps: interactive required-key prompts, step 34
personality-catalog prompt scrub and managed-install service overlays.

## Profile credentials and environment

The selected profile's `.env` is read (regular, non-link file up to 1 MiB; BOM and latin-1
fallback) with python-dotenv syntax: `export`, comments, quoted multi-line values, bare keys
ignored, malformed lines skipped. As upstream `load_hermes_dotenv`, a non-blank `.env` value
beats the process environment; a blank or absent one falls through. `HERMES_HOME`,
`HERMES_MANAGED_DIR`, `GATEWAY_STATUS_REPORT_URL` and `HERMES_INSTALL_STATE_DIR` are launch-only
and never read from `.env`. Non-ASCII is stripped from `*_API_KEY`/`_TOKEN`/`_SECRET`/`_KEY`
values. The process environment is never mutated; no other profile's file is opened. All three
provider adapters, the Firecrawl settings, the gateway `API_SERVER_*` settings and
`HERMES_YOLO_MODE` resolve through this one resolver; the ambient Anthropic and OpenAI key host
scoping is unchanged. `profile show` still never opens `.env`. #221/#224 added python-dotenv
`${VAR}`/`${VAR:-default}` interpolation, `.op.env` gap filling, project `.env` fallback/sibling
isolation and the managed `.env` overlay (`profile_env.rs`,
`config::credentials::tests::{dotenv_values_interpolate_like_python_dotenv,
layered_files_follow_upstream_precedence_and_interpolation}`). Open gaps: external secret
sources/vault backends and credentials stored directly in `config.yaml`.

## Profile persona prompt

Buffered and streamed Chat Completions CLI turns load a bounded UTF-8
`SOUL.md` from the selected profile and send it as the leading system
message. The persona stays out of the stored transcript. Linked files and
distribution profiles with a persona are refused. Pinned wire comparisons
cover named-profile selection, streamed and buffered turns, and a missing
persona. Anthropic Messages sends the persona in the top-level `system`
field, while Responses uses `instructions`. Pinned comparisons cover
buffered and streamed requests, tool replay, and no-persona cases. Distribution
ownership rules, contextual truncation, legacy roster handling, and
injection scanning remain open.

## Profile-local skill discovery

`hermes skills list` reads bounded metadata from the selected profile’s
`skills/` tree and supports JSON output. Local directory and file opens
refuse links. The pinned catalog comparison checks shared name, description,
and category fields. `--enabled-only` follows global and platform disable lists.
The `all` and `local` sources expose profile-local results. The hub and builtin
source flags return empty results until their catalogs are ported. Skill
installation remains open.

## Model-facing skills tools

`--toolset skills` (and the gateway default, `platform_toolsets.api_server` including
`skills`) offers upstream's `skills_list` and `skill_view` with the pinned schemas.
`skills_list` returns name, description and category of enabled, platform-compatible skills
sorted by category then name, with the optional `category` filter and upstream's empty
message. `skill_view` resolves a name, directory name or relative path (a duplicate name is
refused as ambiguous, `plugin:skill` falls back to `plugin/skill`) and returns SKILL.md with
tags, related skills, linked `references`, `templates`, `assets` and `scripts` and the
`metadata` and `compatibility` fields. A second call with `file_path` reads one linked file.
Absolute paths, `..` components and symbolic links are refused with upstream's error texts,
a missing file lists `available_files`, and disabled or unsupported skills return upstream's
errors. Files over the 256 KiB skill cap are refused; that text is a Rust addition. Output
uses Python `json.dumps` separators and key order.

The persisted per-session system prompt gains upstream's `## Skills` index between the tool
guidance and the memory blocks, only when a skills tool is offered. Rows are grouped by
category, one-skill categories print a bare row, descriptions are clipped at a word boundary
to `skills.index_desc_limit` (60 to 1024, default 60), and `metadata.hermes` activation
conditions follow the offered tools. A `chat -q` session uses the shorter one-shot wording.
The index is built once and persisted, so later skill edits do not change a stored prompt.

Also open for the read tools: plugin, external and project skill roots and tiers, readiness
reporting (`required_environment_variables` are always empty and `setup_needed` false), SKILL.md
preprocessing, the discovery cache, usage counters, view de-duplication, `skills.auto_load`, and
the hermes-agent help guidance.

## Model-facing `skill_manage`

The `skills` toolset also offers upstream's `skill_manage` (order `skills_list`, `skill_view`,
`skill_manage`) with the pinned schema: one advertised `operations` array of per-action shapes
(`create`, `patch` targeted or full rewrite, `write_file`, `remove_file`, `delete`). The legacy
flat single-op shape and the `edit` alias are still accepted. The schema description's
description-width follows `skills.index_desc_limit`. Batches (max 20 ops) validate every op shape
and the one-destructive-op-per-file clobber rule before any effect, then snapshot every touched
skill and restore all of them on the first failure (`failed_index`, `completed_before_failure`,
`all touched skills rolled back`); `delete` must be the sole op. Name (`^[a-z0-9][a-z0-9._-]*$`,
64 chars), category, frontmatter (name and description mapping, 1024-char description, non-empty
body), the 60..1024 `skills.index_desc_limit` description budget, the 100,000-char SKILL.md cap,
the 1 MiB supporting-file cap, `references|templates|scripts|assets` file paths and upstream's
error texts, shape hints for a text slot filled in the wrong action, and patch matching (the
`patch` tool's exact, line-trimmed, whitespace, escape and similarity chain, with `file_preview`
on a miss) follow upstream. Every open, read, rename and delete goes through no-follow directory
handles, so a symlinked skill, category, support directory or file is refused with `Path escapes
allowed directory: symbolic links are not followed`; writes use a temporary file plus rename. A
delete refuses `hermes-agent` and skills flagged `pinned` in `skills/.usage.json`, validates
`absorbed_into`, and removes an emptied category directory.

The tool is classified as an external effect (durable checkpoint). Upstream's `skills.write_approval`
(default off) stages the call under `pending/skills/<id>.json` and returns `staged`, `pending_id`,
`gist` and the review message instead of writing. The opt-in `skills.guard_agent_created` scan
reuses the memory threat patterns on the written text (only findings the write introduces block).
When `skill_manage` is offered the tool guidance gains `SKILLS_GUIDANCE` and the memory guidance
switches to the "Skills come first" wording; the `## Skills` index text is unconditional upstream
and unchanged.

Deviations: `remove_file SKILL.md` is refused (upstream would delete the manifest), a
`<other>/SKILL.md` file path is refused instead of creating a nested skill, a `.`-component file
path is normalized as Python does. Open: the curator guards (locks, pinned
sidecar writes, ownership ledger, archive-on-delete, `absorbed_into` consolidation rules), the
usage and audit ledgers and prompt-cache clearing, `skills.create_dir` and external roots, the
advisory skill linter (`lint_warnings`), upstream's `skills_guard` scanner (pattern set and
report text), cross-profile not-found hints, a cross-process lock (the lock is in-process), YAML
parse-error detail, and `system_prompt_preview` fidelity for non-ASCII widths.

Staged writes are reviewed in the interactive CLI with `/skills pending`, `approve|apply <id|all>`,
`reject|deny|drop <id|all>`, `diff <id>` and `approval|mode [on|off]` (upstream
`write_approval_commands.py`: same listing, usage, `Approved N skills write(s).`/`Failed:` and
`Rejected ...` texts). `diff` prints the full content of a create, a unified diff against the
on-disk file for edit, patch and write_file (a patch is folded through the same matcher approval
runs, else `(patch would fail: ...)`), and per-op sections for a staged batch that diff against
earlier ops. Approval replays the payload through `skill_manage` itself with only the staging gate
bypassed, so validation, size limits and no-follow handling apply; a failed replay keeps its
record. Record ids must be plain file names. `approval on|off` persists `skills.write_approval` via
`set_config_value`, re-reads it to verify, and replies `skills.write_approval set to 'on'.` /
`Failed to set skills.write_approval: ...`; the `skill_manage` gate reads the config per call, so it
takes effect in the running session (CLI and gateway share the handler). Deviations: other `/skills`
subcommands answer `not supported by this port yet`; the gateway `/skills` review answers a buffered (non-stream) chat message starting `/skills` before any model turn (gate-off notice unless writes are staged, unknown-subcommand reply, `diff` cut at 3000 chars with the pending-file pointer; the API key is the only identity so upstream's per-sender slash gate, off without `allow_admin_from`, does not apply; streaming and messaging platforms are not ported); the gateway `/memory` answers the same way through the shared memory review (no gate-off notice or diff upstream; `approval on|off` is persisted to `memory.write_approval` and read back); the `[auto]` tag renders for
`background_review` records but the port has no background reviewer that writes them; upstream has no `hermes skills`
pending subcommands, so none were added.

Interactive `chat` without `--toolset` offers the toolsets named by the profile's
`platform_toolsets.cli` (todo, memory and skills when unset, or `hermes-cli`/`hermes`), as
upstream's CLI does; any `--toolset` flag replaces that default. Deviation: the workspace-bound
`file` and `terminal` toolsets and `web` are only offered through their explicit flags.

Authenticated gateway chat uses the same profile persona reader in all three
provider modes. The pinned gateway comparison verifies that unauthorized
requests do not read the persona, request fields cannot override it, and the
persona stays out of stored history.

## Hard-wrapped patch anchors

The hard-wrap fallback (`whitespace_collapsed`) collapses every Python `\s+` run,
Unicode whitespace included (NBSP, U+0085, U+2000 family, U+3000, `\x1c`-`\x1f`),
to one space on both sides and maps the result back to original byte spans, so
Unicode-whitespace occurrences count toward ambiguity like any other. A pattern
with leading or trailing whitespace is declined. Original layout, rival anchors
and unchanged bytes around the span are preserved.

## Unicode-normalized patch anchors

The `unicode_normalized` fallback runs after `escape_normalized` and before
hard-wrap, as upstream orders it (fuzzy_match.py lines 240-250, chain at 311-322).
Both sides are mapped through the pinned `UNICODE_MAP` (smart quotes, dashes,
ellipsis, minus, NBSP and the Zs space family); an exact then a line-trimmed
match is mapped back to original byte spans, dropping matches that start inside
an expansion such as an em dash. Replacement keeps each region's typography by
applying only the old-to-new edits, using a port of `difflib.SequenceMatcher`
opcodes (autojunk included), then re-indents as the other fuzzy strategies do.
Ambiguity is refused without `replace_all`. The Rust-specific refusal for
overlapping line-trimmed windows is kept (upstream would splice them). The
upstream `indentation_flexible` and `trimmed_boundary` strategies can never fire
after `line_trimmed` fails (their match sets are subsets of it), so they are not
ported separately. Upstream's quote/backslash escape-drift checks for non-exact
strategies remain open.

## Similarity patch strategies

`block_anchor` then `context_aware` run last, after every precise strategy
missed (fuzzy_match.py lines 253-310, tiering at 326-330). `block_anchor`
needs at least two pattern lines, normalizes Unicode on both sides, requires
the stripped first and last lines to match, and scores the middle lines with
`SequenceMatcher.ratio()` (the ported opcode matcher): at least 0.50 for a sole
anchored candidate, 0.70 when several compete; a two-line pattern needs no
score. `context_aware` needs the first line, last line and every non-blank
line to be at least 0.80 similar after stripping. Spans cover whole lines and
reuse the fuzzy re-indent and `\\n` drift guard. More than one approximate
match is refused, and `replace_all` never applies to them (it reports the
strategy name).

## read_file gutter recovery in patches

When no precise strategy (exact through hard-wrap) matches the raw `old_string`,
a verbatim read_file paste is stripped before the similarity tier runs
(fuzzy_match.py lines 481-555). The strip needs every non-blank line numbered,
strictly consecutive numbers (blank lines may lose their prefix but consume a
number) and at least two numbered lines; one numbered line is allowed but then
matches only whole lines (`line_trimmed`). Recovery is skipped when the stripped
text is blank or the file itself has `N|` lines. `new_string` is stripped with a
one-line minimum; a partly numbered `new_string` is refused with the pinned
`GUTTER_NEW_STRING_ERROR`, and identical stripped strings with the identical-strings
error. Only precise strategies may match the stripped text, never similarity.
A success adds `GUTTER_STRIPPED_NOTE` to the `note` (before any boundary note);
a miss appends `GUTTER_MISS_SUFFIX` to the no-match error. Targeted patch and V4A
hunks (including the context-hint retry window and validation) share this path.
Gaps: the gutter regex uses ASCII digits (Python `\d` also accepts other Unicode digits).

## Context compaction

Rust compacts model history with the pinned upstream default (lean tail mode).
Config keys are `compression.enabled`, `threshold` (0.50), `threshold_tokens`,
`protect_first_n` (3), `protect_last_n` (20) and `model.context_length`
(256,000 when unset, upstream's fallback) and `model.max_tokens`. Before each
model call the runtime estimates the history like `estimate_messages_tokens_rough`
(ceil UTF-8 bytes / 4 over each upstream-shaped message dict, CJK counted per
character) and compacts at `threshold_tokens`: the ratio is floored at 0.75
below a 512K window, the 64K minimum is capped at 85% of the input window, and
`threshold_tokens` lowers it.

The window keeps the first `protect_first_n` messages (none after a prior
handoff), a tail sized by the lean budget (2.5% of the window, clamped to
10K-25K tokens and to half the trigger), anchors on the newest user turn and
assistant reply, and never splits a tool-call group. The summarizer receives
`[system, typed turns..., user]` with no tools: real roles are preserved so tool
output cannot pose as a user turn. The reply becomes a handoff row with the
upstream prefix and end marker, placed to alternate roles or merged into the
first tail row. Orphaned tool results are dropped and unanswered calls stripped.

The replacement history is stored in a `compactions` table next to the
unchanged `messages` rows; `transcript` still shows every row. A resumed
session reads the newest compaction plus the rows after it. One compaction is
attempted per turn; a failed summary follows the failure fallback below. Compare with:

```sh
cargo build --locked -p hermes-cli
/tmp/hermes-venv-gw/bin/python tests/compare_compaction.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The summary call is one non-streaming, tool-less request with no output cap added.
Chat Completions sends `{model, messages}`. Anthropic Messages sends
`build_anthropic_kwargs` output for `[system, ...]` with `max_tokens=None`: `system`
text, the model's output limit as `max_tokens`, and tool calls and results rewritten
as assistant text (`tool_history_for_request`, since the request declares no tools).
Responses sends `_CodexCompletionsAdapter` output: `instructions` from the system
message, the shared chat-to-Responses `input`, and `store: false` (no `include`,
`reasoning` or tools). Each adapter keeps its own endpoint and credential rules. The
gateway (`hermes gateway`) compacts like upstream's agent loop: persisted when the
model sees the whole stored session, in memory for this turn when the client supplied
history. Compare the request bodies with:

```sh
/tmp/hermes-venv-gw/bin/python tests/compare_compaction_native.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

Other upstream strategies are recorded as open: `tail_mode: legacy`
(0.20 x threshold tail), micro-compaction, native Responses compaction,
external context engines and per-model `model_thresholds`.

## Compaction summary-failure fallback and anti-thrash state

When the summary request fails, compaction follows upstream's `_on_summary_failure`
and `compress()`. Access/quota (401, 402, 403, quota), network (connection,
TLS), truncated and empty-content failures, an empty reply, and the first two
overloads abort: the history is sent unchanged and nothing is stored. Any other
failure (no provider, timeouts, bad JSON, unknown errors, the third consecutive
overload) replaces the window with the deterministic fallback summary
(`_build_static_fallback_summary`: historical task from the last user ask, completed
actions, blockers, relevant files, last dropped turns, prior summary snapshot, issue
anchors) behind the normal handoff prefix. `compression.abort_on_summary_failure: true`
turns every failure into an abort.

Each failure arms a cooldown that blocks further automatic compaction: 600s with no
provider, timeouts 60/300/900s on a ladder (truncation has its own ladder), 30s for
bad JSON, network and empty content, otherwise 60s; a longer live deadline is never
shortened and the error text is kept. A healthy summary clears the cooldown and the
ladders. A completed boundary arms the real-usage verdict: the next provider-reported
prompt size at or above the trigger adds an ineffective strike, one below clears the
strikes. A replacement that would not shrink the estimate is rejected before commit
with one strike. Two strikes block automatic compaction; after 300s a probe runs with
the count lowered to one strike. The fallback streak counts consecutive fallbacks.

The state lives in a durable `compaction_guards` row per session (wall-clock times),
so a new process resumes the same cooldown, strikes and recovery window. Tests:
`crates/runtime/tests/compaction.rs`, `compaction/guard.rs` unit tests and
`crates/sqlite/tests/compaction_guard.rs`. Not covered by a pinned Python
comparison.

Classification follows `_classify_summary_failure` and `_is_summary_access_or_quota_error`:
the Chat Completions, Anthropic Messages and Responses adapters return a typed
`ModelFailure` (kind, HTTP status, usage) inside the `AdapterError`, and the guard reads
the status and kind first. 401/402/403 are access (never 429, which is `rate_limit`);
408/429/502/504 or a timeout are the timeout ladder; 503/529 are overload; a connection or
certificate failure is terminal network; an invalid body is JSON decode; an empty or
`finish_reason=length` response is empty or truncated. The upstream quota and credential
markers and the `timeout`, `expecting value`, `empty content`, `overloaded` texts are still
read as upstream does; the broader legacy text markers (`401`, `forbidden`, `connection`,
`truncated` ...) apply only to errors an adapter did not type (the fixture model, tests).

A distinct summary model is `auxiliary.compression.model` when `provider` is `auto` and no
`base_url` or `api_key` is set (the pinned defaults have no `compression.summary_model`
key). Summary calls then go to that model on the main endpoint. When it fails with
anything but no-provider, the failure state is cleared and the main model retries once at
once (`_fallback_to_main_for_compression`); an access error on the first attempt stays
terminal. Spend of both attempts, and of any call that got a response but failed
validation (empty, truncated), is recorded under the `compression` task.

A structural no-op (no window, nothing eligible) arms a 300s backoff without an
ineffectiveness strike and lifts as soon as the transcript has more messages. Two fallbacks
in a row bench the summary model: the window is compacted with the deterministic fallback
(no reason text) without a call, streak-neutral, with one probe per 300s window. One
ineffectiveness strike and a middle window under 10% of the trigger skip the call the same
way. Neither skip honors `abort_on_summary_failure`. The backoff, the probe deadline and the
streak persist in the guard row (upstream keeps the backoff in memory on a compressor that
outlives the turn; a turn here is a fresh load).

Custom providers (`hermes_cli/config_providers.py`, `runtime_provider_custom.py`,
`auxiliary_client._resolve_named_custom_branch`): `providers:` entries are scanned before the
legacy `custom_providers:` list, both deduplicated by provider key and by (name, URL, model).
A name matches an entry by `custom_provider_aliases` (lower-cased name or key, spaces to `-`,
`custom:` prefixed or bare); `auto`/empty match nothing; a canonical built-in name
(`openai`, `anthropic`, `openrouter`) is claimed only by a `providers:` entry under that key.
`enabled: false` hides an entry; entries need a name and a URL (`base_url`, `url` or `api`,
camelCase accepted). The route is `model.provider` (main model, chat, gateway and cron) or
`auxiliary.compression.provider`. An explicit `--base-url`/`--api-mode` or route `base_url`/
`api_key` composes over the entry. Key order: explicit key, inline `api_key`, `key_env`
(which beats an unusable placeholder inline key; a declared but unset variable warns), else
`no-key-required` with a warning. An unrecognised `api_mode` is ignored and the URL decides.
`extra_headers` ride on every request. A `custom_providers` mapping warns and yields no legacy
entry. Differences: `key_cmd` is never run, credential pools and host-gated env keys are not
consulted, `extra_body`, TLS settings and `session_affinity_header` are not applied, and a
`model.provider` that names no entry keeps the plain `model.base_url` route instead of
upstream's unknown-provider error. `inherit_from` belongs to plugin auxiliary tasks upstream
(it never applies to `compression`) and is not ported.

Open: other `auxiliary.compression` provider kinds (OAuth, pool), `message.refusal` and prose refusal detection,
`classify_api_error`'s body-text verdicts (billing and context-overflow wording on a
status the guard does not recognise), the Codex stall class, tool-result summaries inside
the fallback, and the gateway hygiene cooldown rows.

## Pure cron due planning primitives

`hermes_runtime::cron_planning` provides deterministic, side-effect-free planning
for normalized interval and one-shot occurrences. It computes elapsed-time interval
advances, one-shot recovery grace, interval grace, and tentative due/missed plans.
The caller supplies effective catch-up policy, eligibility after claim and occurrence
checks, and any one-shot hold or outage extension. A plan is not authorization to
execute: a scheduler must persist repairs and claims and enforce fencing atomically.
`plan_cron_due` adds tentative due/missed and provisional advancement for the
supported numeric cron subset in a supplied IANA timezone. The caller supplies
resolved effective grace, including upstream cadence and cache behavior, and must
verify that a nonmanual stored occurrence matches the expression. A failed cron advance
returns `NeedsRecovery` instead of assuming a dispatch is safe. Resolving naive
timestamps, missing or stale next-run recovery, job store access, scheduler
integration, ledger writes, execution and delivery remain unimplemented. No
scheduler is activated by these primitives.

## Durable cron claim groundwork

`hermes_sqlite::SqliteCronClaims` stores one claim per job in the selected Rust
profile's SQLite state. Concurrent attempts are serialized by SQLite; an opaque
token makes a stale release unable to remove a later claim. Claims survive reopen
and never expire automatically. Recovery requires an explicit release of the observed
claim after the caller resolves whether the previous execution may still be running
or produced effects. Release does not mark completion or suppress a later duplicate. An explicit finish
atomically records success or failure for the exact claim and releases it. A terminal
outcome survives reopen and prevents a new claim for that job and occurrence; a
stale token cannot finish a later claim. The caller must normalize occurrence IDs,
check eligibility, and coordinate job state updates before any future dispatch. This API
alone is not a dispatch fence and does not authorize execution or delivery.

The pinned Python reference (`cron/jobs.py::claim_job_for_fire`, `claim_dispatch`,
`mark_job_run` and `_claim_is_live`, at `403e21026342e4fb5856fee10926213e10b9e678`)
uses the locked JSON job store, owner and timestamp claims, expiry and liveness
checks, and coordinates claim state with job scheduling and completion. This Rust
groundwork intentionally does not claim Python parity or interoperate with that
store. It has no TTL, heartbeat, owner liveness, one-shot dispatch counter, job
updates, or atomic coordination with the JSON job store. Rust tests cover concurrent
claim attempts, reopen, explicit release, terminal outcomes and stale-token rejection; no Python
differential test applies to this distinct storage contract.

## Explicit cron scheduler tick

`hermes cron tick --enable-scheduler-tick --confirm-python-scheduler-stopped` performs
one scheduler pass over the profile's `cron/jobs.json` (upstream `cron/scheduler.py`
tick and `cron/jobs.py::get_due_jobs`, `mark_job_run`, pinned `403e210`). Both flags
are required; nothing starts it implicitly, it never loops, and it has no outbound
delivery, so cron stays inactive until cutover. `--now` supplies a fake clock for tests.
Supported jobs are those of `cron run` (prompt-only one-shot, interval, numeric cron)
plus `catch_up`, `grace_minutes`, `repeat`, and the status fields the tick itself
writes. Per job, a bad record is reported and skipped without stopping siblings.

Semantics: missing `next_run_at` is recovered; a stored cron occurrence off the
expression lattice is re-anchored without firing; an already finished occurrence is
advanced past, never replayed; the pure planners decide due/missed. Within grace a job
fires. Beyond it, recurring jobs with catch-up (job flag, else on unless
`grace_minutes` is set) fire once with the next run fast-forwarded and
`last_dispatch.kind = catch_up`; without catch-up they skip to the next slot. A
one-shot more than 120 seconds late runs only with `catch_up: true`; otherwise it is
retired as `completed` with `last_status = missed`. A recurring job's `next_run_at`
is advanced and `last_dispatch` stamped before dispatch, then recomputed from the
completion time with `last_run_at`, `last_status`, `last_error`, `failure_streak`,
`last_failure` and `repeat.completed`; one-shots and exhausted repeat limits become
`enabled: false, state: completed`.

Claims: each fired occurrence is claimed durably (timestamped, SQLite `claimed_at`),
the turn runs through the same path as `cron run`, and the exact claim is finished
with its outcome. A claim older than `--claim-ttl-seconds` (default 1800, upstream's
one-shot TTL) or dated in the future is stale: the tick finishes it as failed, which
fences that occurrence from replay (at-most-once), and continues. Fresh claims, and
claims with no timestamp (written before this column existed), block the job and
need `cron resolve`. Liveness of the old owner is not checked, so keep the TTL above
the longest run.

Interop with `cron run`: both go through `require_prompt_only` (`cron_run.rs`): the
defaults `cron create` writes (`no_agent: false`, `skills: []`, null pins, `deliver:
local`) are accepted; any non-default skills, script, no-agent, monitor, `context_from`,
model/provider pin, workdir, interpreter or reasoning effort is refused with a message
naming the field and the `cron edit` fix, before any claim is taken.

Open: Python ledger rows (`missed xN`, executions), `cron.catch_up_missed` beyond the
config read, dispatch-hold and outage grace extension, timezone-migration repair,
unreachable-model and quota retry ladders, claim heartbeats, completed one-shot
retention sweep, cron cadence cache, scripts, skills, toolsets and delivery (see
"Cron job management").
Tests: `crates/cli/tests/cron_tick.rs`, `crates/sqlite/tests/cron_claims.rs`; no
Python differential test applies to this tick.

## Cron job management

`hermes cron create|edit|remove|pause|resume|run|cancel|incidents|notepad` port
`cron/jobs.py` (`create_job` 1775, `update_job` 2086, `pause_job` 2141, `resume_job`
2163, `rearm_oneshot` 2248, `remove_job` 2283, `claim_job_for_fire` 2710,
`mark_job_run` 2466) and `hermes_cli/cron.py` (812-1040), pinned `403e210`.

- Lookup is the exact ID, then a case-insensitive name; an ambiguous name is an error
  listing the IDs (`resolve_job_ref`, 1936). There is no ID-prefix match.
- Every load-modify-save of `jobs.json` runs under `<cron>/.jobs.lock` (advisory lock,
  30s timeout then in-process only, as `_jobs_lock` 298-349).
- `--catch-up on|off`, `--wrap-response/--no-wrap-response/--inherit-wrap-response`,
  `--grace-minutes` and `--timezone` (`""` clears), `--model ""` clears, `--pin` only
  pins when the job has no model and `--unpin` clears both (`_apply_pin_update` 1988).
  Grace is validated against the post-edit schedule kind (`jobs_invariants.py:45`); a
  timezone may be pinned on any kind.
- Pause refuses a finished job and does not rewrite it. Resume recomputes `next_run_at`
  (a past recurring slot stays due); `--at`/`--run-now` re-arm one-shots.
- `cron run` refuses a paused/disabled/completed job with `NOT_RUNNABLE_ERROR`
  (`cron/constants.py`, pinned by `tests/hermes_cli/test_cron.py:700`). A run before the
  stored slot is an extra fire that keeps the slot and repeat budget (`extra_fire.py`);
  a due run (or none stored) is the occurrence and advances the record.
- `cron cancel` releases the exact claim in one transaction and records a terminal
  `cancelled` outcome; the running turn's claim watcher interrupts it and the job is
  stamped `last_status: cancelled` with no failure (`jobs.py:2377`).
- Incidents (`cron/incidents.py`): keyed by job and normalized error signature in
  `cron/executions.db`; ack closes and silences repeats; success resolves open ones.
- Gaps, with upstream evidence: (1) `detected -> alerted` needs a delivered failure
  ping (`scheduler.py:3064-3065`, only for outcome `delivered`/`not_configured`,
  `scheduler_bookkeeping.py:32-51`); with the port's local-only delivery the outcome is
  always `suppressed`, so incidents stay `detected`, as upstream does for `local`.
  `gateway/delivery.py` in the port reports every non-local target as failed.
  (2) Skills, scripts, no-agent and monitor jobs: upstream builds the run prompt in
  `scheduler_prompt.py:310-` (skill expansion, script output, `context_from`) and runs
  scripts in `scheduler_script.py`; the port has no cron prompt builder or script
  runner, so tick/run refuse such jobs. (3) `agent.log` lines for cron runs need the
  diagnostics feature's log appender; not wired here.
Tests: `cron_create`, `cron_edit`, `cron_edit_job`, `cron_run`, `cron_incidents`,
`cron_notepad`, `cron_cancel_live` and `hermes-sqlite` `cron_incidents` unit tests.

## Numeric cron expression calculation

`hermes_runtime::cron_expression` computes the next occurrence without starting
scheduling or delivery. It supports five fields with numeric values, three-letter month and weekday
names, wildcards, lists, ascending ranges, and steps, using IANA wall time and the pinned Python fold and
gap behavior. Standard aliases from `@yearly` through `@hourly`, including `@annually`
and `@midnight`, expand into five-field forms. Expressions with longer names,
unsupported aliases, equal or descending ranges,
weekday 7 with a step, steps starting at the field maximum, seconds, years, and special day modifiers are rejected
explicitly. An impossible schedule returns a separate no-occurrence error after
50 years. The generated reference fixtures use croniter 6.2.4 and the pinned
`cron/jobs.py::compute_next_run` wall-clock algorithm; timezone database versions
can affect historical or future transitions. Recovery and dispatch remain separate.

## Explicit prompt-only cron execution

`hermes cron run JOB --confirm-python-scheduler-stopped` runs one explicitly
selected profile job's current `next_run_at` occurrence using the configured model,
with no tools or outbound delivery. It supports prompt-only one-shot, positive
interval, and supported five-field numeric cron schedules with offset-qualified
timestamps. For cron, the stored occurrence must be minute-aligned and reproducible
from the expression in the job's IANA `timezone` or the profile's configured
`timezone:`; absent or invalid zones, unsupported cron syntax, and mismatches are
refused before a claim. The occurrence is normalized to UTC. Rust claims and terminal outcomes prevent
replaying that occurrence, including after a failure or restart. `cron status JOB`
shows its Rust outcome without requiring the job to be runnable. Supply
`--occurrence TIMESTAMP` to inspect a prior occurrence or a deleted job.
A session setup failure before dispatch releases the exact claim; a failed or
stale release is reported for manual recovery. The model response goes to stdout after the turn and outcome
are committed, and the session ID appears on stderr.

The JSON job store remains unchanged: this command does not advance intervals,
retire one-shot jobs, or coordinate with Python's scheduler. Stop the Python scheduler
for the entire operation and reconcile its job state before restarting it; otherwise
Python can dispatch the same occurrence. A new JSON `next_run_at` is required before
an interval can be run again. This narrow manual mode is not Python scheduler parity,
and does not implement scripts, skills, toolsets, delivery, catch-up, or automatic
scheduling. No approval is needed because no tools are exposed.

An interruption can leave a permanent claim, even if the session committed. Inspect
`cron claim JOB` and the printed `cron-TOKEN` session with `hermes transcript`, and
verify the original process has stopped. Then use `cron resolve JOB --token TOKEN
--outcome succeeded|failed --confirm-stopped` to fence the occurrence with the
operator's chosen terminal outcome. Resolving a live claim can incorrectly fence an
active execution; neither command detects process liveness. Failed occurrences remain
fenced and require an intentional new occurrence rather than an automatic retry.

## Tool-result projection during compaction

Compaction projects old tool results before choosing the window with the pinned
upstream one-line summaries. The summarizer reads original rows, and the
retained window uses the projected rows; the source transcript is unchanged.
Specialized stubs exist for `terminal` (command, exit code, output line count,
and the last output line on failure), `read_file`, `write_file`, `search_files`
(`total_count`), `patch` (replace or V4A shape), `memory`, `todo_list` and
`process_manage` (non-zero exits other than a kill are marked `FAILED`). Every
tool gets the ` FAILED: <error>` suffix for an `error` or `success: false`
payload, and a call an approval or write guard refused (`BLOCKED`, `blocked`,
`pending_approval`) becomes the upstream "BLOCKED, not run" line with the
no-consent warning. Other tools get the generic stub; one with several
arguments, or a nested argument, keeps its full result because argument order
and Python reprs are not preserved. The pinned comparison covers fourteen
specialized, failed and refused cases. #207 added specialized stubs for browser/web/delegate/execute_code/skills/vision/
clarify/cronjob, duplicate-result back-references, multimodal image stripping and
byte-exact archive-before-stub pointers (`runtime/src/compaction/{summarize,archive,media}.rs`;
`runtime/tests/compaction.rs`). `summarize.rs` unit tests cover each summarizer;
the remaining lean/legacy/micro/native compaction caveats are in the top table row.

## System prompt rebuild at the compaction boundary

After a compaction commits, the stored session system prompt is rebuilt, as
`_rebuild_system_prompt_at_boundary` does: the persona is read again, the memory
blocks are reloaded from disk (replacing the frozen load-time snapshot or a
legacy pinned one), the new text replaces the `system_prompt` column, and the
running model swaps it in, keeping any request-level system text layered after
it. An unchanged prompt writes nothing and leaves the model alone. A gateway turn
that supplies its own history compacts for that turn only and keeps its prompt.
Tool-schema refresh, the `_retain_seeded_system_prompt` seeded-prompt path and
the drift log line are not ported. Tests: `crates/runtime/tests/compaction.rs`
(three prompt-rebuild cases) and `crates/cli/tests/compaction.rs`.

## Oversized compaction summary input

Summary requests sample oversized records in evenly spaced slices anchored
on the newest record. Gap and elision markers preserve the order of retained
data. Typed reconstruction closes tool calls across gaps and carries orphan
results as assistant data. Prior summaries are bounded separately, and the
latest user language reference still uses the full source. Pinned differential
scenarios cover oversized tool batches, sampled records, and prior summaries.

## Compacted task snapshot

After summary generation, compaction grounds the historical task section in
the latest eligible user turn being summarized. It uses the same redactor
as summary input, bounds long snapshots, and preserves other summary sections.
Synthetic-only histories do not generate a user snapshot. Pinned cases cover
canonical and legacy headings, redaction, and bounded representations.

## Uncached recurring cron grace

The pure planner can compute half-period grace from two supported IANA-local
occurrences and apply the Python floor, cap, and override rules. Transition
cases that can diverge from the supported cadence calculation return an
explicit error. Fixtures cover uncapped gaps, DST, and due-window boundaries.
The upstream cadence cache and dispatch integration remain open.

## Compaction anchor index

Lean compaction appends the pinned `_build_anchor_index` ledger: PR/issue
numbers, commit SHAs, branches, file paths, error strings, `@handles` and URLs
harvested from the compacted turns with the upstream patterns. Each category is
ranked by frequency then recency, capped, deduplicated, trimmed of trailing
punctuation, filtered for the session-owner noise handles, and cut off together
with every later category once the 7,000-character budget is exceeded. The
whole section is redacted and an existing anchor heading is preserved. The
pinned comparison checks the issue line. Unit tests cover every category, the
caps and the budget cut-off. Skill-scaffold user turns (`/skill`, bundle and gateway
auto-load) are read in their typed form first (`_typed_user_text`), as they are for
the task snapshot, the focus hint and the fallback summary; the registry of
exact auto-load payloads has no producer here, so only the footer-based boundary
applies. The pinned comparison does not yet cover the other categories.

## Missing cron next-run proposals

The pure recovery helper proposes the saved one-shot instant when run status
and grace permit it, or advances a positive interval in elapsed time and
returns the result in the profile timezone. Checked arithmetic refuses
unrepresentable instants. Pinned fixtures cover grace and DST boundaries.
Store updates, scheduling, and naive timestamp recovery remain open.

## Configured MCP server inventory

The read-only `hermes mcp list` command reports server names, transport kind,
filter counts, and enabled status from the selected profile. The pinned
comparison covers explicit empty include filters and legacy disabled settings.
URLs, commands, headers, and environment values stay out of the output.
Connection, discovery, subprocess, and tool invocation paths remain open.

## Built-in persistent memory

Upstream sources: `tools/memory_tool.py`, `tools/memory_tool_store.py`,
`approval/threat_patterns.py`, `agent/system_prompt.py` (`_memory_parts`,
`_tool_guidance_block`) and `agent/prompt_builder.py` (`build_memory_guidance`).

The `memory` tool (toolset `memory`, `hermes chat --toolset memory`, and by default
the gateway like `hermes-api-server`) edits `<profile>/memories/MEMORY.md` and
`USER.md`. Entries are joined by `\n§\n`; limits come from
`memory.memory_char_limit` (2200) and `memory.user_char_limit` (1375), and
`memory.memory_enabled` / `memory.user_profile_enabled` (default on) disable a
store and narrow the schema's target enum. The schema, error texts, and JSON result
shape (key order, Python separators) follow upstream. Actions are `add`, `patch` and
`remove`, as a one-item or multi-item `operations` batch or the legacy top-level
shape; `replace` is refused with upstream's text because the pinned tool no longer
offers it. Verified behavior: exact-then-typography-folded unique matching with
closest-entry hints, duplicate adds ignored, batches all-or-nothing against the
final budget, refusal to empty a store except by one lone remove, overflow errors
with current entries, the three-failures-per-turn terminal result, drift refusal
with a `.bak.<ts>` snapshot for oversized free-form text, a whole-store lock,
atomic writes, and strict-scope injection and exfiltration scanning (including
invisible Unicode) on adds and patched entries. Poisoned entries already on disk
become a `[BLOCKED: ...]` placeholder in the prompt snapshot only.

Prompt placement matches upstream: the session prompt is SOUL.md, then the memory
guidance (only when the tool is offered), then the MEMORY.md and USER.md blocks;
request system text (gateway `system` messages, run `instructions`) is appended
after it at send time and never stored, as upstream's ephemeral prompt is. The
blocks are read once when the prompt is assembled, so a write mid-turn changes
the files but not the prompt.

The assembled prompt is persisted once per session in
`session_metadata.system_prompt` (first writer wins) and reused verbatim on every
later turn for the CLI (`chat --resume`), the gateway (Chat Completions, runs,
explicit, named and derived session IDs) and cron (each run is a new session and
stores what it sent). It is rebuilt and re-persisted only when the stored text is
NULL or empty, as upstream does. A new session reads SOUL.md and the memory files
fresh; a write in one session reaches only later sessions. Python snapshot
imports carry the `system_prompt` column, so an imported session resumes with its
original prompt. `memory_snapshot` is now redundant and no longer written; rows
that only have it (older Rust builds) still resume: the pinned blocks seed the
rebuilt prompt, which is then stored. Chat Completions, Anthropic Messages and
Responses all send the same text, and the blocks are sent whenever a store is
enabled, as upstream does without the tool.

Ported: the threat scan NFKC-folds content (`unicode-normalization`) before matching, so full-width variants such as `ｉｇｎｏｒｅ` hit; invisible code points are still checked on the raw text.

Open gaps: write-approval gating and staged writes, the background-review delete
gate, external memory
providers, `/memory` commands and nudges, hosted-feature denial, persisting the
whole system prompt per session (Rust pins only the memory blocks; persona and
guidance are rebuilt each turn, and cron runs do not pin), upstream's creation of the `memories/` directory at load (Rust creates it on first
write), error-text length bounding, and following symlinked store files (Rust
refuses them). Unit tests cover each action and error path; CLI tests cover the
prompt order for all three adapters, disabled stores, and the frozen snapshot.

## Session listing

Upstream: `hermes_cli/sessions_cmd.py::_listing_scope` / `_cmd_list` and
`persistence.sqlite.conversation._store.sessions.list_sessions_rich`.
Rust: `hermes sessions list` in `crates/cli/src/main.rs`, backed by the
read-only `hermes_sqlite::list_sessions` query.

Ported: list only the selected Rust profile; default limit 20, bounded to
1–200; default excludes automated sources (`cron`, `webhook`, `push`,
`kanban`, `tool`, `oneshot`) and zero-message rows; `--source` selects one
source and includes its empty rows; `--all` includes all sources and empty
rows. Results are ordered by latest message timestamp, message sequence when
timestamps are absent, then stored end/start time, descending, with session ID
as a stable tie-breaker. Output uses only
IDs, stored counts, source, title, and activity time; transcript contents are
not selected. A missing database prints `No sessions found.` and does not
create a profile database. SQLite journal, WAL, or SHM sidecars cause a refusal
so the command does not trigger journal recovery or read a partial WAL state.

Coverage: CLI fixtures check default source/empty filtering, explicit source,
`--all`, ordering, limit validation, transcript privacy, missing database, and
unchanged database bytes. The pinned Python `SessionDB` uses a separate schema
and storage location; this Rust command lists only the Rust profile store, so
there is no direct same-database CLI differential. Its selection rules and
ordering were compared against the pinned `_listing_scope` contract.

Open gaps: upstream also projects compression-lineage tips and inherited
activity, filters hidden/archived rows and child/delegate sessions, maps local
gateway surfaces, and prints previews/workspace labels/relative times. Rust
currently shows each stored session row with metadata available in its own
schema. Listing is not available for the upstream Python database until that
store is explicitly imported.

## Session stats

Upstream: `hermes_cli/sessions_cmd.py::_cmd_stats` at the pinned commit. Rust:
`hermes sessions stats`, backed by the read-only `hermes_sqlite::session_stats` query.

Ported: total sessions (excluding `archived`/`auto_archived` rows when those columns exist),
total stored message rows, per-source session counts for `cli`, `telegram`, `discord`,
`whatsapp` and `slack` (only non-zero sources print), and database size in MiB. A missing
database prints zero totals without creating it; journal/WAL/SHM sidecars cause a refusal.
No message content is selected. Evidence:
`hermes_sqlite::stats_tests::{counts_sessions_messages_and_sources,archived_sessions_are_excluded_when_columns_exist,a_missing_database_is_empty}`
and CLI `sessions_stats::{reports_session_message_source_counts_and_size,a_missing_database_reports_zero_without_creating_it}`.

Open gaps: upstream counts through its own session/message repositories (source filtering and
archived defaults) and formats sizes from its store location; the Rust schema counts stored
rows directly and does not project lineage.

## Memory CLI

Upstream: `hermes_cli/main_agent_cmds.py::cmd_memory` (`off`, `reset`) and
`hermes_cli/memory_setup.py::cmd_status` at the pinned commit. Rust: `hermes memory status|off|reset`
in `crates/cli/src/memory_cmd.rs`.

Ported: `status` shows MEMORY.md/USER.md enablement, memory-tool availability from the CLI
toolset and built-in store flags, and the configured provider (or `(none — built-in only)`);
`off` clears `memory.provider` through the comment-preserving config editor; `reset` lists the
existing MEMORY.md/USER.md files with sizes, gates deletion on a typed `yes` or `--yes`,
honours `--target all|memory|user`, refuses non-regular files and reports an empty store.
Evidence: `memory_cli::{status_reports_built_in_settings_and_provider,
off_clears_the_provider_and_keeps_comments,reset_deletes_selected_files_after_confirmation,
reset_reports_nothing_to_do_when_files_are_absent}`.

Open gaps: external provider setup/status plugin details, managed providers, provider
configuration writes and `setup` remain unported.

## Log viewer

Upstream: `hermes_cli/logs.py` (`tail_log`, `list_logs`, `_LineFilter`) and
`hermes_cli/subcommands/logs.py` at the pinned commit. Rust: `hermes logs` in
`crates/cli/src/logs_cmd.rs`.

Ported: the known log names, `list` with sizes and ages, last-N tailing with chunked reads for
files over 1 MiB, level/session/`--since`/component filters, unstamped continuation lines
inheriting the record verdict above them, and a live `--follow` loop. Evidence:
`logs_cli::{list_reports_log_files_with_sizes,tail_prints_the_last_lines_and_a_header,
level_session_and_component_filters_keep_continuations,since_shows_only_recent_records,
unknown_names_and_missing_files_fail_with_actionable_text}`. Chat/cron turns append `agent.log`
with size-based rotation from `logging.max_size_mb`/`logging.backup_count`
(`logs_cmd::tests::{appended_lines_use_the_upstream_format_and_are_redacted,appends_rotate_when_the_size_limit_is_crossed,zero_backups_truncate_the_current_log}`);
the gateway.log writer and age retention remain open.

Open gaps: the Rust port does not write these logs yet; the root-home `update`/`handoff` logs
are read from the selected profile rather than the default root; canonical logger-name mapping
is skipped; `--follow` is implemented but not covered by an automated test.

## Delivery ledger store

Upstream: `gateway/delivery_ledger.py` (`record_obligation`, `mark_attempting`, `mark_delivered`,
`mark_failed`, stale/terminal pruning) at the pinned commit. Rust: `SqliteDeliveryLedger` in
`crates/sqlite/src/delivery_ledger.rs`.

Ported: profile-scoped durable rows with `pending`, `attempting`, `delivered`, `failed` and
`abandoned` states; one attempt per `mark_attempting`; a failed attempt records its error and
retry time and abandons at the three-attempt cap; due rows are ordered oldest first; rows left
`attempting` by a dead gateway are recovered as `failed` with a retry time; stale rows expire
to `abandoned` and old delivered/abandoned rows are pruned. Evidence:
`delivery_ledger::tests::{records_attempts_and_delivers,failures_retry_and_abandon_at_the_cap,
due_rows_respect_the_retry_time_and_order,interrupted_rows_are_recovered_and_stale_rows_expire}`; `delivery::tests::ledgered_delivery_records_success_and_failure` covers the router recording obligation, attempt and delivered/failed outcomes.

#216 added owner-pid/process-start liveness, dead-owner claim/adoption sweeps, redelivery
markers (`Recovered reply`, reconnect and flood), flood retry parsing, reconnect-only/dead-target
filtering and backoff tiers (`delivery_ledger` and `delivery` tests;
`gateway/delivery.rs::tests::cron_delivery_records_full_obligations_and_retries_with_backoff`).
Open gaps: the default router still refuses live platform senders (so non-local delivery is
recorded as failed unless a sender is injected), cron `delivery_queue.py` handoff, and some
upstream settlement edge cases.

## Terminal config

Upstream: `hermes_cli/config_defaults.py` (`terminal.*`) and `tools/terminal_tool.py`
(`_get_env_config`, `_parse_env_var`) at the pinned commit. Rust: `TerminalConfig` in
`crates/config/src/terminal.rs`.

Ported: typed reads for `terminal.backend`, `timeout`, `cwd`, `home_mode`, `lifetime_seconds`,
`process_wait_auto_notify`, `client_env_passthrough` and `docker_mount_cwd_to_workspace` with
their upstream defaults; malformed scalars, null and unknown flag words keep their own
default instead of failing the section, and the defaults are checked against the typed schema. `terminal.timeout` is wired as the default command timeout when a call omits one.
Evidence: `terminal::tests::{defaults_to_local,reads_the_backend,reads_timeout_and_cwd,
reads_flags_lifetime_and_passthrough,null_or_unknown_flags_keep_their_defaults,
defaults_agree_with_the_typed_schema}` and `terminal::tests::profile_timeout_sets_the_default_for_calls_without_one`.

#203/#224 added Docker/container settings and the `TERMINAL_ENV` bridge
(`terminal::tests::reads_docker_settings`, `env_backfills_omitted_keys_but_config_wins`,
`bridges_config_values_and_reports_docker_image_pin_provenance`). Open gaps: `terminal.cwd`
parsed but the local tool keeps the workspace cwd; `home_mode`/`lifetime_seconds`/
`client_env_passthrough` incomplete for non-Docker backends; `process_wait_auto_notify` awaits the
wait/poll notification path; remaining keys (`temp_dir`, `env_passthrough`, `modal_mode`,
`degraded_mode`, grace and oneshot waits) remain open.

## Status command

Upstream: `hermes_cli/status.py` (`show_status`, `_render_summary`, `_SECTIONS`) and
`hermes_cli/subcommands/status.py` at the pinned commit. Rust: `hermes status` in
`crates/cli/src/status_cmd.rs`.

Ported: the banner and one-screen summary (model, provider, authenticated provider names from
key presence, gateway, configured platforms, cron jobs), plus `--full` sections for the
environment, terminal backend/timeout/cwd, the API-key catalog, platforms, cron and session
counts/size; `--deep` implies `--full` and reports that probes are not ported. Evidence:
`status_cli::{summary_reports_model_providers_platforms_and_jobs,
full_report_adds_environment_terminal_keys_and_sessions,deep_marks_the_unported_probes}`.

Gateway liveness uses the fingerprinted pid file (`hermes_config::gateway_pid`), model providers
are real providers (not key labels), `TERMINAL_ENV` overrides the backend, and an engaged ESTOP
prints its banner (`status_cli::status_shows_estop_and_terminal_env_override`). Open gaps: the
Nous tool gateway, apikey-provider detail rows, platform connection probes, the footer, config
drift and deep connectivity probes.

## Backup snapshot

Upstream: `hermes_cli/backup.py` (`create_quick_snapshot`, `_QUICK_STATE_FILES`,
`run_quick_backup`) and `hermes_cli/subcommands/backup.py` at the pinned commit. Rust:
`hermes backup --quick` in `crates/cli/src/backup_cmd.rs`.

Ported: timestamped snapshot directories under `state-snapshots/`, copying the Rust profile's
critical files (`sessions.sqlite3`, `config.yaml`, `.env`, `cron/jobs.json`), a size manifest,
atomic staging and publication (a failed snapshot removes its staging directory, and hidden
staging directories are never listed or pruned as snapshots), label collisions with a numeric
suffix, sidecar refusal for SQLite stores, and pruning beyond the quick retention limit. Evidence:
`backup_cmd::tests::{quick_snapshot_copies_files_and_writes_a_manifest,
labels_collide_into_a_suffix_and_prune_keeps_the_newest,pruning_deletes_old_directories,
no_state_files_reports_empty_without_publishing,
a_failed_snapshot_leaves_no_staging_and_hidden_dirs_are_not_snapshots}` and CLI
`backup_cli::{quick_snapshot_copies_state_files,labels_collide_into_a_suffix,
sidecars_and_the_unported_full_backup_fail_with_actionable_text}`.

Full ZIP backup/restore, `--output`, manifest validation, atomic rollback and default-name
pruning are now ported in #237 (see docs/parity/PACKAGING_OPERATIONS_PARITY.md and the backup section below).
Open gaps remain manifestless upstream zips/common-prefix layouts, memory-provider paths,
ZIP64/archive memory bounds, cross-process `.backup.lock`, symlinks/empty dirs, mode-bit storage,
SQLite live-holder coordination/`--keep-host`, and quick-snapshot CLI restore.

## Session search

Upstream: `tools/session_search_tool.py` (`_dispatch`, `_discover`, `_list_recent_sessions`) at
the pinned commit. Rust: `session_search` in `crates/tools/src/session_search.rs`, backed by
`hermes_sqlite::search_sessions`.

#205 completed the five shapes: FTS5-ranked discovery with adaptive/full hydration and
bookends, scroll around an anchored message id, read (whole/head-tail), search-in-session over
the compression lineage, and browse; hidden-source exclusion, cron demotion, rewound vs
compaction-archived visibility, role/date/exclude filters, tool-call argument search and derived
snippet redaction (read remains verbatim). Evidence: `sqlite/src/session_search.rs` tests
(`fts_ranking_prefers_denser_matches_and_supports_boolean_prefix_queries`,
`searches_tool_calls_and_cron_demotion_by_lineage`) and `tools/src/session_search.rs` tests
(`discovery_returns_ranked_sessions_with_hydration_bookends`,
`scroll_returns_anchored_window_and_nearest_snap`,
`search_in_session_is_scoped_to_lineage_and_returns_one_hit_per_message`,
`discovery_redacts_derived_secrets_but_read_stays_verbatim`,
`full_detail_hydrates_every_hit_and_filters_compaction_summaries_from_bookends`). Remaining
caveat: reads are bounded to the selected profile store and sidecars are refused rather than
mutating the database.

## Web tools

Upstream: `tools/web_tools.py`, `web_tools_extract.py`, `web_tools_truncate.py`,
`plugins/web/firecrawl/provider.py`, `utils/url_safety.py` at the pinned commit.
Rust: `crates/cli/src/web.rs` and `web/{safety,text,tests}.rs`; `--toolset web`
and gateway `platform_toolsets` entry `web`.

Ported: the `web_search` and `web_extract` schemas verbatim (toolset `web`);
the Firecrawl backend over REST (`POST /v2/search`, `POST /v2/scrape` with
`formats: ["markdown"]`, `timeout: 60000`), cloud `https://api.firecrawl.dev`
with `FIRECRAWL_API_KEY` as a bearer token, or a self-hosted
`FIRECRAWL_API_URL` (with or without a key). Search: limit default 5, clamped
1 to 100, hits sliced to the limit, `{"success": true, "data": {"web": [...]}}`,
empty-query error, `Firecrawl search failed: ...` and the
`Error searching web: Web tools are not configured. ...` text. Extract: at
most five URLs, string or `{url|href}` items with upstream's invalid-item error,
whole-call refusal for a URL carrying a provider token (also percent-encoded),
per-URL refusal of private, loopback, link-local, CGNAT, reserved, ULA and
cloud-metadata targets (DNS-resolved, fail closed, ambiguous authorities such
as userinfo or backslash refused, IPv4-mapped IPv6 seen through, redirect
target re-checked), `HERMES_ALLOW_PRIVATE_URLS` (explicit false wins over config) and
`security.allow_private_urls` / legacy `browser.allow_private_urls` lifting everything but the
metadata floor, `security.fake_ip_ranges` (undeclarable ranges dropped, default empty), the
trusted `multimedia.nt.qq.com.cn` HTTPS host, `HTTP <code> from origin[: reason]` for origin errors, the
60 second scrape timeout text, char budget 15000 (clamped 2000 to 500000) with
the 75/25 head and tail window, line snapping, `[TRUNCATED]` footer,
`[IMAGE: alt]` placeholders, binary-payload errors, `{"results": [{url, title,
content, error}]}` shape, and "Content was inaccessible or not found". Errors
are bounded to 2048 characters and page text and errors pass the provider-token
mask. Vendor response bodies are capped at 16 MiB. Both tools are read-only
external calls with no approval prompt upstream; they are `ReplaySafe`, so
recovery after an interruption re-issues the read.

Tests (mock Firecrawl server on a loopback port, public literal IPs as page
targets so nothing leaves the machine): search shape, limit, auth header,
backend failure, missing credentials, extract content, private and metadata
blocking without a backend call, redirect into private space, secret URLs,
truncation, limit clamping, origin errors, binary and image pages, token
masking, invalid items, the five-URL cap, toolset wiring, and SSRF unit cases.

Result caches (`tools/web_result_cache.py`, `web/cache.rs`): `web_search` is memoized in
process, keyed by (backend name, case-folded whitespace-collapsed query, limit bucket), with
a per-key single-flight lock so concurrent identical queries share one vendor call. The
vendor is asked for the bucketed count (10/20/50/100, rounding up) and the caller's count is
sliced out; only `success: true` responses are stored. `web_extract` caches each successful
page on disk under the profile's `cache/web` (a legacy `web_cache` directory is kept when it
exists and the new one does not): body `{host-slug}-{sha256(url\nmarkdown\nbackend)[:16]}.cache.md`
and the sidecar `extract-index.json` (digest to `url`, `file`, `title`, `fetched_at`,
`content_sha256`, `final_url`, newest 500 kept, atomic replace). `web.cache_enabled`
(default on), `web.cache_ttl_minutes` (default 20, clamped 1 to 1440) and
`web.cache_exempt_hosts` (exact, `*.` or parent domain) are read; loopback, private, LAN and
single-label hosts are never cached; pages over 2,000,000 characters are skipped. A hit sits
after the secret-URL, private-URL and website-blocklist gates, is refused as a miss when the
index path escapes `cache/web`, the body no longer matches its recorded digest (when a
`final_url` or digest exists), or the recorded `final_url` now fails the blocklist or the
private-address check; the live fetch then re-gates the redirect. Hits go through the normal
truncation pipeline and report the requested URL. Tests: `web/tests.rs` (memo sharing,
TTL, failures, disabled, cache layout, exemptions, blocklist on final URL, tampered body)
and config parser tests.

Backends and selection: Tavily (`/search`, `/extract`, `TAVILY_BASE_URL`),
Perplexity (`/search`, `/sdk/content/snippets` with the URL-path-word query,
`PERPLEXITY_BASE_URL`), Exa (REST `/search`, `/contents`), Parallel (REST
`/v1beta/search`, `/v1beta/extract`, `PARALLEL_SEARCH_MODE`), Keenable (keyed
`/v1/search`, per-URL `/v1/fetch`, origin-error detection), SearXNG
(`SEARXNG_URL`, score-sorted) and Brave free (`BRAVE_SEARCH_API_KEY`, count cap
20), with upstream's result shapes, positional extract alignment ("Extract
backend returned no result for this URL"), redirect-target re-gating, vendor
error texts, and the search-only extract refusal. `web.search_backend` /
`web.extract_backend` pin one capability, `web.backend` serves both (`nous`
maps to Firecrawl), and with nothing stored the first credentialed backend wins
(tavily, perplexity, exa, parallel, keenable, firecrawl, searxng, brave-free,
else firecrawl). A stored name the port lacks fails with the strict-selection
error. Credentials resolve through `credentials::secret`; the `web` config
section is read from the profile's `config.yaml`
(`hermes_config::web::WebConfig`). Tests drive each backend against loopback
servers (`web/backend_tests.rs`).

#220 added DDGS, xAI, OpenAI-native marker, keyless tiers (anonymous Exa/Parallel MCP,
Firecrawl cloud and Keenable), `web.provider_tier` routing, the keyless rescue ring and the
managed Nous Tool Gateway / Perplexity (`tools/src/web/{ddgs,xai,keyless,managed}.rs`;
`web/backend_tests.rs`). Open gaps: Exa/Parallel REST error wording vs SDKs; `web.extract_char_limit`
and `web.extract_timeout`; storing full text of truncated pages (footer keeps upstream's
"could not be stored" variant); HTTP `Interrupted` cancellation; the `search` subset toolset;
`WEB_TOOLS_DEBUG`; DNS pinning at connect time (Rust-fetched pages are not rebinding-pinned);
netmask-form CIDR entries. Managed-scope pins and keyless tiers are now ported.


`security.website_blocklist` (`tools/website_policy.py`, `plugins/web/firecrawl/provider.py`,
`tools/web_tools_extract.py`): ported in `web/policy.rs` and
`hermes_config::web::WebsiteBlocklist`. Domains and shared files (relative paths
against the profile, `~`, BOM, comments, URL-form rules, de-duplicated by
pattern and source) normalize to hosts; bare hosts match exactly or as a parent
domain and `*.` rules glob. `web_extract` refuses a blocklisted URL before any
backend call and again for a redirect target (after the private-address check
for Firecrawl, before it for other backends), with upstream's message and a
`blocked_by_policy` `{host, rule, source}` entry. A malformed config fails open.
Tests: `web/policy.rs`, `web/tests.rs`, config parser tests. Gaps: the 30 second
policy cache (Rust re-reads per call), `fnmatch` `[seq]` classes, keyless-rescue skipping, and the vision,
browser, skills-hub and image-source consumers.


## Cron, session import, and CLI follow-through

Compared with Python Hermes at `403e21026342e4fb5856fee10926213e10b9e678`.

| Capability | Upstream reference | Evidence and scope | Change |
| --- | --- | --- | --- |
| Profile cron catch-up | `cron/missed_runs.py::job_catches_up` | Python lookup and Rust tick fixture agree on the default, explicit per-job booleans, one-shots, and grace limits. Execution ledger parity remains open. | [#140](https://github.com/tomer362/HermesAgentRust/pull/140) |
| Profile-local skill inspection | `hermes_cli/skills_hub.py::do_inspect` | `skills_inspect` verifies metadata, readable bounded preview, and local lookup. Registry lookup remains open. | [#141](https://github.com/tomer362/HermesAgentRust/pull/141) |
| Per-model reasoning | `hermes_constants.py::resolve_reasoning_config` | Config unit tests cover spelling and fallback. `provider::responses_reasoning_fields_follow_profile_effort` exercises per-model precedence on the wire. Scope is the native Responses transport. | [#142](https://github.com/tomer362/HermesAgentRust/pull/142) |
| Imported session flags | `persistence/sqlite/_schema_ddl.py` | `tests/compare_session_import.py` compares archive, auto-archive, and pin flags from Python SessionDB with Rust metadata. Native archive and pin operations remain open. | [#143](https://github.com/tomer362/HermesAgentRust/pull/143) |
| Interactive transcript export | `hermes_cli/cli_session_mixin.py::save_conversation`, `hermes_cli/session_export.py` | `slash_commands` verifies the current transcript, selected profile, and no-clobber writes. The native JSON schema, lightweight rendering, and existing redactor are narrower than the canonical Python export. | [#144](https://github.com/tomer362/HermesAgentRust/pull/144) |


## Integrated branch review

- Interactive chat retains profile-selected default tools. One-shot chat selects tools explicitly, so transport fixtures and callers that omit `--toolset` receive the original tool-free request.
- Interactive and streamed gateway dispatch honor the native `skill_manage` write policy, including staging when review is enabled. The interactive skill fixture covers staging and approval.
- A model switch recalculates model-dependent reasoning behavior. The Responses loopback fixture covers a custom provider's default model followed by an interactive model switch to a model with reasoning disabled.
- Python import loads the active transcript and leaves soft-deleted turns in the source snapshot. The differential fixture compares that transcript with Python `SessionDB.get_messages`.
- The V4A differential compares normalized ambiguity messages, including match counts and line excerpts.

## Background review

Source: `agent/background_review.py`, `agent/review_signals.py`, `agent/agent_init.py`, `agent/turn_context.py`
(`_tick_memory_nudge`), `tools/memory_tool.py` (`_background_delete_gate`), `tools/skill_manager_guards.py`,
`tools/skill_manager_scan.py`, `approval/write_approval.py`. Tests: `tests/background_review.rs`
(loopback) and `tests/background_review_followups.rs` (gateway, drop, `/model`, usage, file tools),
`hermes_config::review` and `background_review` unit tests.

- Cadence: user turns since the last memory review (`memory.nudge_interval`) and tool-calling iterations
  since the last skill review (`skills.creation_nudge_interval`), default 10, `0` off; a `memory` or
  `skill_manage` call in the turn resets its counter; a resumed session starts at prior user turns
  modulo the interval. The review is on unless `auxiliary.background_review.enabled` is false
  (upstream default on), and runs detached after an interactive chat turn and after a gateway turn (chat
  completions buffered and streamed, `/v1/runs`; one reviewer per session, kept in memory, at most 256
  sessions). One-shot runs and cron never review (upstream `skip_background_review`). The session waits up to
  60 s for one in flight when it closes. A review that comes due while one runs is dropped, as upstream's `prepare_background_review_run` does; the managed-local idle queue and the bounded requeue of preempted reviews are gaps (this port has no managed llama-server). The summary goes to stderr only; no outbound delivery.
- Model: the main route (non-streaming, own tool set), or `auxiliary.background_review` when it names a
  provider and a model, through `auxiliary::resolve` (then the 24 most recent messages replay behind a
  digest of older turns); an unresolvable route warns and falls back to the main model. The main route is read
  when a review starts: `/model` (including `--once` and its restore) and each gateway turn move it; a running
  review keeps its own.
- Usage: every model call of the fork is recorded on the parent session as a `session_model_usage` row under
  task `background_review` (never its counters or transcript), also when the review fails part-way.
- Prompts: upstream's memory, skill and combined prompts verbatim (memory-only trigger, skill-only, both).
- Tool surface: `memory` (only on a memory-triggered review), `skill_manage`, `skills_list`, `skill_view`,
  plus `read_file` / `search_files` when the parent session has them (a workspace of the fork's own, so its
  reads leave the parent's repeat-read state alone; the workspace cannot reach profile skills, so these reads
  do not satisfy the skill read-before-write guard); anything else is blocked with upstream's denial wording. 16 model calls, 300 s.
- Writes: staged with origin `background_review` under `memory.write_approval` / `skills.write_approval`;
  memory `patch`/`remove`/`replace` is staged even with the gate off (the proposal message is printed);
  `skill_manage delete` is refused (no agent-ownership ledger to verify), and `edit`/`patch`/`write_file` over
  an existing file/`remove_file` need a `skill_view` of that file in the same review. Skill writes are always
  scanned (only introduced findings block) and the scan runs again when the staged record is approved.
- Gaps: see the TODO item (`max_input_tokens`, `extra_tools`, reasoning effort, idle deferral and preempt
  requeue, curator pin/lock/ownership guards, `/refine`, notification modes).

## Inbound gateway router

Source: `gateway/session.py` (`build_session_key`, `_session_key_namespace`), `gateway/authz_mixin.py`
(`_is_user_authorized`, `_get_unauthorized_dm_behavior`), `gateway/run_inbound.py` (admission,
`_hm_offer_pairing_code`, `_hm_send_unauthorized_decline`), `gateway/run_inbound_unauthorized.py`,
`gateway/run_busy.py` (busy acknowledgement), `gateway/slash_commands_session.py` (`/new`, `/reset`),
`gateway/config.py` / `config_loader.py` (top-level and `gateway:` keys, platform blocks),
`session_rules/session_ids.py`, `locales/en.yaml`. Tests: `router::tests`, `authz::tests`,
`session_key::tests`, `settings::tests`, `routes::tests`, `crates/runtime/tests/interrupted_tools.rs`.

- Session keys: `agent:main` / `agent:<profile>` / `agent:main~` namespaces; DMs per chat id (sender
  fallback, thread after the chat); groups add the sender when `group_sessions_per_user` (default on)
  except inside a thread unless `thread_sessions_per_user`; the Slack scope precedes the chat id.
- Authorization order: `{PLATFORM}_ALLOW_ALL_USERS`, paired users, then the union of
  `{PLATFORM}_ALLOWED_USERS`, the Telegram group user list (groups only) and `GATEWAY_ALLOWED_USERS`
  (`*` allowed, comma lists or JSON list literals); a group chat id in `TELEGRAM_GROUP_ALLOWED_CHATS`
  admits the chat; with no list at all `GATEWAY_ALLOW_ALL_USERS` decides; default deny. A message with
  no sender id or from a bot is refused.
- Unauthorized DMs: per-platform `unauthorized_dm_behavior`, email → ignore, a non-default global
  choice, `dm_policy` (pairing/allowlist/disabled), then a configured allowlist → ignore (for Telegram
  its own and group lists count too), else pair. Pair sends upstream's code text with the `-p <profile>`
  hint, rate-limited per sender (a refusal is also rate-limited); decline sends the configured or default
  text once per sender per 24 h, stamping before sending; ignore logs the owner hint. Groups never pair.
- Routing: `sessions/gateway_routes.json` maps each key to a `%Y%m%d_%H%M%S_<8 hex>` session (this
  port's own file). `/new` and `/reset` (configurable `reset_triggers`, `@bot` suffix stripped) stop the
  running turn, drop queued messages and reply "✨ Session reset! Starting fresh." or "✨ New session
  started!" (no session info or tip line).
- Busy sessions: `display.busy_input_mode` or `HERMES_GATEWAY_BUSY_INPUT_MODE`; `interrupt` (default)
  cancels the running turn and runs the new message next, `queue` waits (`steer` is served as queue).
  The acknowledgement is upstream's interrupting/queued text with the "N min elapsed" detail, at most
  every 30 s per session; iteration and running-tool details and the onboarding hint are not sent.
  Messages run in arrival order. The interrupted turn's dangling tool calls are closed with an error
  result (effect `unknown` when the call had started) so the next turn can run.
- Turns: the profile's model and `platform_toolsets.<platform>` (bundle `hermes-<platform>`), the stored
  session, the typing indicator refreshed every 4 s, and the reply sent to the message's chat (thread in
  metadata) chunked to the platform limit, only the first chunk replying to the message. A failed turn
  answers "Sorry, I encountered an error."; an interrupted one answers nothing.

## DM pairing

Source: `gateway/pairing.py`, `hermes_cli/pairing.py`. Tests: `pairing::tests`, `crates/cli/tests/pairing_cli.rs`.

- Store under `<profile>/platforms/pairing/`: `{platform}-pending.json` (random 16-hex request id →
  salted SHA-256 hash, salt, user, name, `created_at`), `{platform}-approved.json`, `_rate_limits.json`,
  `_declined.json`, written atomically with mode 0600.
- Codes: 8 characters from `ABCDEFGHJKLMNPQRSTUVWXYZ23456789`, 1 h lifetime, one request per sender per
  10 min, 3 pending per platform; 5 consecutive failed approvals lock the platform for 1 h (a valid code
  is refused too) and a success resets the streak. Approval ignores whitespace and case; request ids
  approve without the code and neither count toward nor are gated by the lockout. Revoke also drops the
  user's outstanding codes (an unreadable pending file is reset).
- CLI: `hermes pairing list|approve|revoke|clear-pending` with upstream's tables and messages, including
  the lockout notice.
- Gaps: cross-process file lock, legacy `pairing/` directory merge, mirroring grants into a configured
  `*_ALLOWED_USERS`, WhatsApp aliases.

## Telegram platform

Source: `plugins/platforms/telegram/adapter.py` (`_normalize_chat_type`, `_source_from_message_for_auth`,
`MAX_MESSAGE_LENGTH`, polling start), `plugins/platforms/telegram/gateway_env.py` (authorization env
names), `gateway/run.py` start-up. Tests: `telegram::tests` (loopback Bot API), `serve::tests`,
`crates/cli/tests/gateway_telegram.rs` (the `hermes gateway` binary against a loopback Bot API and a
loopback Chat Completions provider, including pairing approval through `hermes pairing approve`).

- Selection: served when `platforms.telegram` (or `gateway.platforms.telegram`, `gateway.telegram`) sets
  `enabled: true`, or a token is configured (`token` there or `TELEGRAM_BOT_TOKEN`) and no block sets
  `enabled: false`. `base_url` takes python-telegram-bot's form (`…/bot`, token appended). With a
  messaging platform the API server also runs when `API_SERVER_KEY` is set or `platforms.api_server`
  enables it; without one `hermes gateway` serves the API server alone as before. stdout reports
  `Gateway platform connected: telegram`.
- Inbound: `getMe` and `deleteWebhook(drop_pending_updates=false)` on connect, then `getUpdates` with a
  30 s long poll, `allowed_updates: ["message"]` and the acknowledged offset; transport and API errors
  back off from 1 s to 30 s (or the server's `retry_after`); 401 stops the listener. Text or caption
  becomes the message; `private` → dm, `group`/`supergroup` → group, a topic message in a forum
  supergroup → forum with its thread, `channel` → channel with the sender chat as the user. Usernames,
  else first and last name, name the sender; `is_bot` is carried (and refused by authorization).
- Outbound: plain text (no `parse_mode`), chunked by the router to 4096 UTF-16 code units, the first
  chunk carrying `reply_parameters` with `allow_sending_without_reply`, `message_thread_id` for topics;
  one retry after a 429 asking for at most 10 s; 403 → forbidden, 400 too-long/parse/not-found, 5xx and
  transport → transient. `sendChatAction typing` every 4 s while a turn runs. The token is redacted from
  errors.
- Authorization names: `TELEGRAM_ALLOWED_USERS`, `TELEGRAM_ALLOW_ALL_USERS`,
  `TELEGRAM_GROUP_ALLOWED_USERS`, `TELEGRAM_GROUP_ALLOWED_CHATS`; a configured list suppresses DM pairing.
- Gaps: see the TODO item (formatting, media, edits/streaming, keyboards, mention gating, webhook mode,
  proxies, stall watchdog, DM topic lanes).

## Credential pools and Nous OAuth

Source: `agent/credential_pool.py`, `agent/credential_pool_selection.py`,
`agent/credential_pool_admin.py`, `hermes_cli/auth_commands.py`, `hermes_cli/auth_device_flow.py`,
`hermes_cli/auth_nous.py`, `hermes_cli/auth_error_copy.py`. Tests: `pool::tests`, `oauth::tests`,
`crates/cli/tests/auth_pool.rs` (the `hermes` binary against a loopback model server and portal).

- Store: `<profile>/auth.json` `credential_pool.<key>`, a list of entries (`id`, `label`, `auth_type`,
  `priority`, `source`, `access_token`, `refresh_token`, status fields, `base_url`, `expires_at`,
  `inference_base_url`, `agent_key`, `request_count`, unknown keys carried through). Status fields are
  always written (null when clear); other sections of the file are preserved; writes are atomic with
  mode 0600. A file that is not a JSON object is an error. Timestamps read as epoch or ISO-8601.
- Keys: a custom provider pools under its `providers:` slug, else `custom:<name>` (lowercased, spaces
  to dashes); a built-in under its canonical name (aliases and `route_as` resolved).
- Selection: `credential_pool_strategies.<key>`: `fill_first` (default), `round_robin` (the pick moves
  last and priorities are renumbered), `random`, `least_used` (lowest `request_count`). Every pick
  counts and is saved. Entries with an empty key, `dead` entries and exhausted entries still in
  cooldown are skipped; an elapsed cooldown is cleared to `ok`.
- Exhaustion: `last_error_reset_at` when known, else `last_status_at` plus 5 min for 401, 1 h for 429
  and other statuses, capped at 1 min when the pool has one credential unless the status is 402 or the
  stored `failure_reason` is billing. Every entry sharing the failed key is marked. A refused refresh
  token (`invalid_grant`, `invalid_token`, `refresh_token_reused`, `unauthorized_client`, or a 401/403
  without a code) marks the entry `dead`; a manual dead entry is pruned 24 h later.
- Runtime: the main model client of `hermes chat`, interactive `/model` switches, cron runs and the
  gateway leases a credential from the route's pool, which replaces the configured key. Before a
  request an OAuth entry within 120 s of `expires_at` is refreshed; a 401/402/429 reply first
  refreshes an OAuth entry once (401), then marks the entry and retries with the next one until the
  pool is dry, when the provider's error stands. stderr names each switch. `/model --provider <builtin>`
  needs no key variable when its pool has a usable entry.
- CLI: `hermes auth add <provider> [--type oauth|api-key] [--label] [--api-key] [--portal-url]
  [--inference-url]` (API key from the flag or stdin; default label `api-key-N`; `nous` defaults to
  OAuth), `auth list [provider]` (upstream's row format, `←` on the entry a request would use, status
  text with `_format_wait`), `auth remove|reset <provider> [target]` (exact id, then a 1-based index,
  then a unique case-insensitive label) and `auth refresh <provider> [target]`, with upstream's
  messages.
- Nous device flow: POST `/api/oauth/device/code` (`client_id=hermes-cli`, `scope=inference:invoke`,
  required fields checked), the "To continue" block, then `/api/oauth/token` polling at most every
  second: `authorization_pending` waits, `slow_down` adds a second (cap 30), a non-JSON 408/429/5xx or a
  mitigated 403 backs off (Retry-After, cap 60) until the code expires, other codes end with
  upstream's copy (`expired_token`, `access_denied`, `invalid_grant`, `invalid_client`, else the
  server's description). The entry stores `source: device_code`, the portal, client id, scope, token
  type, `obtained_at`/`expires_in`/`expires_at`, and the portal-supplied inference URL when it is
  absolute https. Refresh sends the refresh token in `x-nous-refresh-token`; 5xx and edge challenges
  keep the credential.
- Gaps: see the TODO item (env/singleton seeding, cross-process lock, leases, per-model cooldowns,
  error-body classification, the other `auth` subcommands and providers, shared Nous store, the Nous
  inference URL as the endpoint, auxiliary and review clients, masked prompt). The browser is never
  opened; `--no-browser`, `--timeout`, `--insecure`, `--ca-bundle`, `--client-id`, `--scope` and
  `--priority` are not accepted.

## Gateway pid file (hermes-config `gateway_pid`)

- Record format, bare-int parsing, `O_EXCL` create and the "both start times known and differ" conflict rule follow `gateway/status.py` (`_build_pid_record`, `write_pid_file`, `_start_times_conflict`, `_read_json_file`).
- Deviation: the conflict rule tolerates the 2 s drift of `START_TIME_DRIFT_TOLERANCE` (`status.py:452-463`) instead of exact equality, so a macOS boot-time adjustment cannot make a live gateway look dead; a recycled pid is never that close.
- Deviation: on macOS/BSD the start time (centiseconds of `ps -o lstart=`, C locale) and zombie state come from `ps`, because the workspace forbids `unsafe_code` and so `proc_pidinfo`/`sysctl` FFI. Liveness uses `kill(pid, 0)` via rustix with `EPERM` counted as alive. Windows records no start time.

## Misc CLI commands (plugins, skills opt/tap/trust, bundles, checkpoints, clipboard, fallback, moa, model, completion)

- `fallback` list/check/remove/clear follow `hermes_cli/fallback_cmd.py` (`cmd_fallback_list`, `cmd_fallback_remove`, `cmd_fallback_clear`) and `fallback_check.py` (`_print_table`, `cmd_fallback_check`, `EntryCheck` JSON fields); the key lookup follows `fallback_config.py:resolve_entry_api_key` (`api_key`, then `key_env`/`api_key_env`).
- `moa` list/delete follow `hermes_cli/moa_cmd.py` (`_print_config`, `_cmd_delete`) and `moa_config.py:normalize_moa_config`; the deletion rewrites only `moa.presets`, `default_preset` and `active_preset`, so other per-preset keys survive.
- `bundles` follows `hermes_cli/bundles.py` and `agent/skill_bundles.py` (`_bundles_dir` expanduser, `save_bundle`, `delete_bundle`, `_load_bundle_file` BOM handling); errors print to stdout and exit 1 (`_fail`).
- `checkpoints` follows `hermes_cli/checkpoints.py` and `agent/checkpoints/maintenance.py` (`store_status`, `prune_checkpoints`, `_workdir_is_observably_gone`, `clear_all`, `clear_legacy`, `_pre_v2_shadow_repos`); confirmations are interactive `[y/N]`.
- `clipboard image` follows `hermes_cli/clipboard_cmd.py` and `clipboard.py` (`_linux_backends`, `_wayland_save`, `_xclip_save`, `_macos_pngpaste`, `_macos_osascript`, `clipboard_image_tools`).
- `skills trust|untrust` follows `main_agent_cmds.py:_cmd_skills_trust` (a non-list value becomes one entry); `skills opt-out|opt-in` use `tools/skills_sync_bundled_ops.py:_OPT_OUT_MESSAGES`; `skills tap` follows `skills_hub.py:do_tap` and `tools/skills_hub.py:TapsManager` (no `--path`, no repo validation).
- `plugins` list/show/enable/disable/config/capabilities/auto-update/remove/pack export|show/validate/idle-tasks come from the pr186 port; the not-found messages follow `plugins_cmd.py:_unknown_plugin_message` and `plugins_cmd_listing.py:cmd_show`. A line-by-line audit of the rest is still open.
- `fallback check --live` follows `fallback_check.py:check_entry_live`/`_judge_answer` (prompt `Reply with exactly: OK`, 512 tokens, 30 s, `answered_by_requested_model`); deviation: error classes are derived from the HTTP status (`live_auth`, `live_rate_limit`, ...) instead of `classify_api_error`, probes run sequentially, and only chat-completions and Anthropic messages routes exist.
- `moa` preset order is read from the YAML document (serde_json maps are sorted); `delete` removes only that entry.
- `checkpoints prune` takes `store_lock` (`pruning.py:store_lock`, a `.<base>.lock` file beside the base) and enforces the size cap with `Pruner.reclaim`/`enforce_size` (reflog expire, `gc --prune=now`, oldest-snapshot round robin, 20 rounds); the take-path `trim`/`drop_one_round` belong to checkpoint creation.
- `clipboard`: WSL/Windows PowerShell strategies mirror `_PS_IMAGE_STRATEGIES`; macOS file-url mirrors `_macos_save_file_image`.
- Open gaps (each also in TODO.md): the model catalog and picker (`hermes model`, `moa configure`, `fallback add`); `skills opt-out --remove` / `opt-in --sync`; `plugins install|update|update-all|search|browse|doctor|check-updates|adopt|trust-update-url|pack install` and the plugins audit.
- `fallback check`: `auth_source` is simplified to `explicit` (inline `api_key`), `key_env`, `env` (provider variables) or `none` (no credential required) instead of the runtime resolver's source names; `api_mode` follows `_fallback_api_mode_hint` (explicit `api_mode`/`transport`, else Anthropic wire from provider or host); the auth error appends `missing_credentials_suffix`, which is empty because no upstream profile overrides `missing_credentials_hint`. Every error, `model_returned` and `base_url` string goes through the exact-secret replace and then `hermes_tools::redact::file_line` (`fallback_check.py:_redacted`); the port has no broader support-text redactor yet.
- `checkpoints prune` sweeps `tmp_pack_*`, `tmp_idx_*`, `tmp_rev_*`, `tmp_mtimes_*`, `.tmp-*` and `tmp_graph_*` older than ten minutes inside the lock, before listing projects, unless `pgrep`/`tasklist` shows a git process (`gitlock.py:clear_stale_tmp_packs`, `_git_proc_running`). Git steps use `HERMES_CHECKPOINT_TIMEOUT` (10-60 s, default 30; gc three times that). Windows gap: orphan detection needs the volume serial number and file index, which stable `std` does not expose, so no project is classified as an orphan there (safe direction), and mount points are not detected.
## `hermes usage` and `hermes insights`

- `hermes usage [--provider P] [--json]` is the upstream account view
  (`hermes_cli/subcommands/usage.py:52`), not a local token report: provider is the flag,
  then `model.provider`, then `HERMES_INFERENCE_PROVIDER`, else `auto`; fetchers exist for
  `openai-codex`, `anthropic` and `openrouter` only (`agent/account_usage.py:632`), with no
  alias resolution. Success prints the block (or `--json` document) and exits 0; no snapshot
  prints one stderr line (`the fetch failed: HTTPStatusError: HTTP 401 Unauthorized`,
  `the provider has no usage endpoint`, `no credential is configured for it`, or the
  cooling-down text) with empty stdout and exit 1. Open: 401 refresh retries, Claude Code
  Keychain/file login, plugin `fetch_account_usage` hooks, Nous credits, `/usage reset`.
- `hermes insights [--days N] [--source S]` ports `InsightsEngine.generate` and
  `format_terminal` (`agent/insights.py:98`, `:404`): every read filters on the session's
  `started_at` (`persistence/sqlite/conversation/usage_analytics.py:41`), the per-model table
  reconciles against the session aggregate (`agent/insights.py:289`), reasoning tokens stay
  out of the totals, and a NULL `source` is `cli`. Open: the gateway formatter, pricing beyond
  the bundled snapshot, and `tool_name` result reconciliation (the port's tool rows carry no
  `tool_name`).
## Sessions command surface

Rust: `crates/cli/src/sessions_cmd.rs`, `sessions_export.rs`, `sessions_filters.rs`, `qmd_export.rs`,
`trace_export.rs`, `sessions_import.rs`, `sessions_retitle.rs`, `sessions_repair_prompts.rs`.
Upstream: `hermes_cli/sessions_cmd.py`, `session_filters.py`, `session_export_md.py`,
`subcommands/sessions.py`.

- Not-found text, confirmation wording (`Cancelled.`; no-answer stdin exits 1 and names `--yes`),
  rename/pin/delete messages and the pinned table follow `_not_found`, `_confirm_or_exit_code`,
  `_cmd_rename`, `_cmd_pin`, `_cmd_pinned` (sessions_cmd.py:74, 55, 928, 949, 967).
- `archive`/`prune`/`export` share one filter set (`--older-than`, `--newer-than`, `--before`,
  `--after`, `--source`, `--title`, ... `--max-tool-calls`, `--dry-run`, `--yes`) with duration
  parsing and window validation from `session_filters.py`. Bare `prune` defaults to 90 days; any
  filter suppresses it. `archive` refuses to run without a filter. `--newer-than` bounds last
  activity, `--before`/`--after` bound start time in every command.
- Bulk archive/prune/pinned/export read every session the store lists (no 200-row cap).
- `export` md and qmd share one renderer (frontmatter, `## Export verification`, SHA256 over the
  body with the digest line set to `pending`), write `<id>-<title-slug>.<fmt>` plus a
  `manifest.jsonl` entry, and refuse to overwrite without `--force`. The id is made path-safe.
- `retitle-skills` considers only each session's first non-rewound user row.
- Gaps: ended-only prune/archive selection (the Rust runtime records no `ended_at`),
  compression-lineage exports, Hugging Face trace upload, multi-session themed HTML,
  `repair-routing`, `repair-profiles`, `discard`, `adopt`, `browse`, gateway-owner prune.
## Diagnostics commands

Rust: `crates/cli/src/{doctor_cmd,doctor_live,debug_cmd,gateway_status,monitoring_cmd,
prompt_size,refresh_prompts}.rs`, `crates/sqlite/src/prompt_refresh.rs`,
`crates/gateway/src/session_prompt.rs`. Upstream pinned at `403e21026342e4fb5856fee10926213e10b9e678`.

- `hermes doctor [--fix] [--live] [--ack ID]` (`hermes_cli/subcommands/doctor.py:9-20`,
  `doctor.py:134-198` `_ack_advisory`/`_print_summary`/`run_doctor`, `DOCTOR_CHECKS` at
  `doctor.py:117-149`): config/.env/terminal/directory/state/skills/profile/key/auth checks, model,
  provider and auxiliary credential validation (a missing key is a failure), `--fix` migrations,
  seeding and scalar `model:` coercion, unknown-advisory exit 2, summary wording and exit 1 on any
  issue. Security Advisories (`doctor_platform.py:407-424`): the catalog lists PyPI packages, which
  a Rust binary cannot have installed, so the row always reads "No active security advisories".
  Auth rows follow `doctor.py:69-91` (`Nous Portal auth`, `OpenAI Codex auth`, `MiniMax OAuth`,
  `xAI OAuth`, the codex-CLI hint). Gateway supervision (`doctor_platform.py:273-299`): the systemd
  linger check runs when a `hermes-gateway*.service` user unit exists; s6 and Windows autostart
  have no Rust service to check. Evidence: `doctor_cli::*` including
  `validates_model_provider_credentials_and_coerces_scalar_model` and
  `doctor_reports_advisories_and_oauth_logins`.
- `doctor --live` (`doctor_live.py:119-176`): Firecrawl/FAL keyed metadata probes, MCP
  `initialize`+`tools/list` (stdio and HTTP), TTS/STT provider probes, `doctor.live_probe_timeout`,
  failed probes become issues. Probe URLs can be overridden with `HERMES_DOCTOR_LIVE_<NAME>_URL`;
  the browser probe reports "not configured" (no Chromium launcher in the port). Evidence:
  `doctor_cli::live_probes_report_each_backend_and_fail_on_bad_credentials`.
- `hermes debug [share|delete]` (`debug.py:508-705`, `debug_summary.py:collect_public_summary`,
  `diagnostics_upload.py`): `share --local` prints the redacted bundle; `share` prints the privacy
  notice, requires `--yes` without a TTY (exit 1), uploads the allowlisted public summary to
  paste.rs with the dpaste.com fallback (`--expire`), records `pastes/pending.json` and sweeps
  expired pastes on every `debug` call (`debug.py:73-120`); `share --nous` mints an upload URL and
  PUTs a gzip envelope (`hermes-debug-share/1`); `delete` removes paste.rs pastes and explains dpaste
  and foreign URLs. Endpoints are overridable with `HERMES_DEBUG_PASTE_RS_URL`,
  `HERMES_DEBUG_DPASTE_URL` and upstream's `HERMES_DIAGNOSTICS_BASE_URL`. Differences: logger and
  exception labels in the summary use a fixed root/builtin allowlist instead of on-disk Python
  module checks; the gzip is stored-block deflate (no compression crate); `pending.json` is
  rewritten atomically without a cross-process lock. Evidence: `debug_cli::*` against a loopback
  server.
- `hermes gateway status [--deep] [-l/--full]` (`gateway.py:5474-5560`, `3810-3815`): upstream's
  no-service wording, pid-file liveness with a start-time fingerprint (a reused pid is refused),
  `--deep` appends the recent gateway log lines (analog of the journal tail). `gateway
  start/restart/stop` and the pid file written by `serve::run` (removed only when it is this
  process's own record). Evidence: `gateway_status::*`.
- `hermes monitoring status` (`main_agent_cmds.py:144-179`): config posture only. Upstream's
  command path never exports; the OTLP exporter lives in the gateway (`agent/monitoring/
  otlp_exporter.py`) and is not ported, so the SDK row reads "not installed".
- `hermes prompt-size [--platform] [--json]` (`subcommands/prompt_size.py`): honors the platform's
  toolsets. Evidence: `prompt_size::platform_flag_resolves_that_platforms_toolsets`.
- `hermes sessions refresh-prompts [--session] [--json]` (`sessions_cmd.py:1392-1426`,
  `_store/prompt_refresh.py:15-45`, `agent/prompt_refresh.py:54-70`, `conversation_loop.py:889-894`):
  records an epoch in `state_meta` (profile-wide or per session, resolved through the compression
  tip, `compression.py:720`), so it survives restarts; the next turn rebuilds the stored prompt once
  and stamps `model_config.prompt_refresh_epoch`. Evidence:
  `refresh_prompts::{refresh_records_an_epoch_and_keeps_stored_prompts,
  one_session_refresh_resolves_through_the_compression_tip,
  a_session_rebuilds_its_prompt_once_after_a_request_and_across_restarts}`.

## Approvals suggest/test, hooks, webhook and MCP add/remove

Upstream at `403e21026342e4fb5856fee10926213e10b9e678`; code in `crates/cli/src/{approvals_suggest,approvals_cmd,hooks_cmd,webhook_cmd,mcp_cmd,file_lock}.rs`, `crates/tools/src/redact/text.rs`. Tests: `crates/cli/tests/{approvals_suggest,approvals_test,hooks_cli,webhook_cli,mcp_add_remove}.rs`.

- `approvals suggest` (`hermes_cli/approvals_suggest.py:33-330`): messages filtered by timestamp window, Rust and OpenAI-format `tool_calls` parsed, hardline and unsafe classes excluded, glob derived from the raw command with the redacted-token fallback to the class key (`:213-224`), existing allowlist entries (globs and class keys) skipped, examples redacted with `redact_sensitive_text(force=True)` (`agent/redact.py:1459`), home folding per `approval/detection/home_fold.py:153-180` (native absolute spellings only). Redactor passes ported (`crates/tools/src/redact/text.rs`, `agent/redact.py:1513-1640`): private-key/PGP/PuTTY/base64-PEM blocks, vendor prefixes, ENV/JSON/CLI-flag assignments, YAML/spaced-config/dotted-config/Python-repr/credential-store assignments, Authorization / secret-header / cookie headers, Telegram/Zhipu/Discord tokens, DB URL and query passwords, webhook/bare-token/userinfo credentials, connection strings, JWTs, force-only `NAME=user:pass`, opt-in strict URL and form-body passes (tests `masks_the_remaining_upstream_shapes`, `masks_pgp_putty_partial_and_base64_private_keys`, `masks_python_repr_secret_fields_and_keeps_metadata`, `masks_spaced_config_assignments_and_keeps_source_code`, `strict_url_and_form_body_passes_follow_the_opt_in`, `credential_store_modes_mask_every_line_format_and_keep_aws_helper`). Not ported: vault/secret-source registries; control-character-split tokens; Webapp link and phone passes; `file_read`/`code_file`/`secret_file` mode distinctions; Telegram escape boundaries; Azure `AccountKey`; `$(secret-reader)`/Helm reference forms. Shell scanner ports (#225): quote-aware shell lexing, wrapper/env-split/carrier payloads, literal-heredoc blanking, full sudo-stdin command-position walk, heredoc/eval deny projections and parser-budget `scan-incomplete` verdict (`crates/tools/src/terminal/{shell,guard}.rs`; tests `parser_budget_flags_upstream_unread_scripts`, `sudo_stdin_walk_matches_upstream_command_positions`, `nested_carrier_payloads_are_discovered`, `env_split_projects_literal_argv`, `approvals_test.rs` cases).
- `approvals test` (`hermes_cli/approvals_test.py:36-136`): same verdict order (container skip, hardline, sudo-stdin guard, `approvals.deny`, yolo / `approvals.mode: off` bypass with profile `.env` `HERMES_YOLO_MODE`, allowlist, dangerous), JSON keys, text layout and exit codes 0/2/3. `approvals.deny` executable projections, heredoc/eval carriers and work bounds are ported (#225; `approvals_test.rs::deny_projections_follow_eval_env_split_quotes_and_data_boundaries`), and the parser-budget `scan-incomplete-deny` verdict is derived (`parser_budget_scan_incomplete_verdicts_follow_upstream`). Remaining drift is limited to the redaction/mode list above and any upstream shell-scanner edge cases not covered by the fixtures.
- `hooks` (`hermes_cli/hooks.py`, `agent/shell_hooks.py`): list/test/revoke/doctor output text, config parsing (`_parse_hooks`, 50 `VALID_HOOKS`, timeout clamp), `_evaluate_result` (exit 2 block, `fail_closed`, dialect parsing) for the "parsed (Hermes wire shape)" line, `script_is_executable` / `_command_script_path` for `bash /missing/hook.sh` and `~/hook.sh`, mtime drift as the upstream string comparison, outbound webhook targets (`agent/outbound_webhooks.py:111-215`), allowlist writes under a `File::lock` lock file, config-order walk in `doctor`, and the Windows `.sh`/`.bash`/`.py` interpreter mapping (`shell_hooks.py:469-482`, cfg(windows), untested here).
- `webhook` (`hermes_cli/webhook.py`): subscribe/list/remove/test with upstream validation (name, delivery target, route profile, cron job reference), signature pin kept on update, `enabled: false` kept, masked secret, signed test POST, insertion-ordered store written atomically under `.webhook_subscriptions.lock`. Gap: upstream's compare-and-swap conflict error is replaced by holding the lock across the whole read-modify-write.
- `mcp add/remove` (`hermes_cli/mcp_config.py:640-767`): suspicious-config validation (`mcp_security.py` byte-identical to the pr186 port), overwrite confirmation, `--env` parsing, header-auth token saved to the profile `.env` as `MCP_<NAME>_API_KEY` with a `${...}` reference in config, confirmation on remove. Gap (no MCP client): the live connect probe, tool discovery and selection, OAuth and `--preset`.
- `crates/sqlite/src/lib.rs::message_payloads_from_db` opens an explicit `--db` path through `resolve_parent` like `connect`/`connect_existing`: only the parent directory is canonicalized (macOS `/var` symlinks), the final component is still `symlink_metadata`-checked and opened with `SQLITE_OPEN_NOFOLLOW`.

## Reconciliation through `dev/port` at `6acfe13`

This section records the post-#196 merged feature work against pinned upstream
`403e21026342e4fb5856fee10926213e10b9e678`. Evidence is Rust unit/integration tests and
loopback fixtures in this repository; upstream Python suites were not run for these entries.

### Prompt-cache lifecycle remainder

Source: `agent/prompt_caching.py`, `agent/prompt_cache_boundary.py`, `agent/prompt_cache_routes.py`,
`agent/prompt_cache_lifecycle/*`. Rust: `crates/providers/src/prompt_cache.rs`,
`crates/providers/src/prompt_cache_lifecycle/{clock,economics,edge,replay,routes,tier,warmer}.rs`,
`crates/config/src/providers.rs`, `crates/providers/src/model/anthropic/cache.rs`.

Ported and tested: machine-paced vs human `auto` tier selection, adaptive 5m -> 1h upgrade,
provider/route TTL ceilings and learned route behavior (`no-cache`, `write-on-hit`, learned
lifetimes, marker preference), custom-provider `prompt_caching` capabilities, static system-prefix
splits and stable-prefix registry, cache clock/tier evidence and economics, edge compaction/offload
decisions, keep-alive replay caps, and the per-chat warmer state machine. Evidence:
`prompt_cache::tests::{auto_tier_follows_session_pace,
route_names_include_configured_and_url_inferred_profiles,
route_ceiling_prefers_named_override_then_profile_data,
effective_ttl_clamps_qwen_alibaba_bedrock_and_measured_routes,
custom_provider_model_capabilities_match_normalized_route_and_exact_model,
stable_prefix_registry_splits_only_proper_prefixes_with_nonblank_tail}` and
`prompt_cache_lifecycle::tests::{routes_learn_no_cache_write_on_hit_and_lifetimes,
route_learned_lifetime_shortens_the_warmer_window, clock_proves_tiers_and_renews_on_reads,
openai_spec_holds_thirty_minutes_renewed_by_a_read,
warmer_replays_the_original_request_capped_at_one_token_and_accounts_it,
warmer_budget_is_three_idle_keep_alives_then_compaction_edge,
two_real_misses_end_warming_and_a_new_turn_does_not_rearm,
running_tool_keeps_warming_past_the_idle_budget_bounded_by_one_rewrite}`.

Wiring and gaps: the Anthropic transport applies cache route/ceilings/static boundaries and the
interactive REPL applies the adaptive tier upgrade; the lifecycle modules are transport-agnostic
and are not yet driven by a host response-path recorder or timer loop for warmer scheduling/route
persistence. Built-in Anthropic/Responses cache request behavior is otherwise unchanged.

### Provider catalogs, capabilities and request quirks

Sources: `hermes_cli/models_catalog_static.py`, `hermes_cli/models.py`,
`hermes_cli/chat_catalog.py`, `hermes_cli/model_search.py`, `agent/auxiliary_client.py`,
`agent/models_dev.py`, `agent/reasoning_effort.py`, `agent/lmstudio_reasoning.py`,
`agent/model_metadata.py`, `agent/codex_responses_adapter.py`,
`agent/provider_route_hooks.py`, `providers/base.py`, `plugins/model-providers/*` at pinned commit.
Rust: `crates/providers/src/{catalog,catalog_data,aux_models,capabilities,context_lengths,provider_data,model_normalize,request_policy,request_trace,probes}.rs`,
`crates/config/src/model.rs`, `crates/providers/src/profiles/*`.

- #204: offline canonical provider catalog, groups/aliases, curated model catalogs, fallback lists,
  picker merge/search/chat catalog, default auxiliary model tables, models.dev mapping, built-in
  capability patches, OpenRouter-schema capability parsing, reasoning-effort vocabularies/clamps,
  LM Studio option clamping, context-length family/endpoint/Codex/Bedrock tables and model-name
  normalization. Evidence: `providers/tests/provider_catalog.rs` (17 tests including
  `canonical_provider_catalog_matches_upstream_rows_and_profileless_fallbacks`,
  `curated_catalogs_match_upstream_tables`,
  `default_auxiliary_models_and_fast_tier_match_upstream`,
  `context_length_defaults_and_matching_match_upstream`,
  `endpoint_scoped_codex_and_bedrock_context_tables_match_upstream`).
- #231: request-time quirks on all three wire adapters: DeepSeek V4 thinking/extra-body and effort
  clamp, LM Studio `allowed_options` probe cache, Ollama show/thinking probe, TokenHub defaults,
  OpenAI-compatible/provider profile effort vocabularies, OpenRouter/Nous extras, profile default
  headers merged with user `default_headers`/`extra_headers`, `max_tokens` parameter routing, and
  in-memory final-body `RequestTrace` (redaction/opt-in, no disk logging). Evidence:
  `cli/tests/provider_request_quirks.rs::{deepseek_v4_emits_thinking_and_clamps_effort_on_the_chat_wire,
  lmstudio_probes_allowed_options_once_and_clamps_the_effort,
  tokenhub_defaults_to_high_and_omits_effort_when_thinking_is_off,
  profile_default_headers_merge_with_user_default_headers,
  custom_profile_declares_the_openai_compat_effort_vocabulary_on_responses}` and
  `providers/tests/provider_request_quirks.rs`.
- Gaps: runtime plugin profile callbacks and credential-refresh hooks; live OpenRouter/Nous
  catalog fetch; Router disk mirror/background warmer (cache is in-memory/seeded); provider-derived
  runtime base URLs (Kimi `sk-kimi-` -> `api.kimi.com`, cached Z.AI base URLs, Actual macOS CA
  bundle); native Gemini/Vertex/Bedrock/Azure adapters; provider `default_max_tokens` and
  `fixed_temperature` application; user `model.default_headers` on auxiliary routes. `ollama_num_ctx`
  and `model.session_affinity_header` are supported by request-policy/custom-provider code but the
  model-level config fields are not separately wired.

### Codex OAuth and Responses request policy

Sources: `hermes_cli/auth_codex.py`, `hermes_cli/auth_codex_browser.py`,
`agent/codex_responses_adapter.py`, `agent/transports/codex.py`. Rust:
`crates/providers/src/oauth/codex.rs`, `crates/providers/src/model/responses.rs`,
`crates/providers/src/model/responses/{route,reasoning}.rs`.

Ported: device-code login, fixed loopback callback (`localhost:1455/auth/callback`) PKCE login,
single-use refresh grant stored in the credential pool, endpoint route classification
(OpenAI API/xAI/Codex backend), issuer identity and wire model stamping, foreign issuer/model
encrypted-reasoning drop, compaction items and message-item id replay, `prompt_cache_key`, native
compaction/profile-reasoning quirks, `reasoning.context`-family handling, xAI/profile-reasoning
routes, and the `invalid_encrypted_content` / token-expiry reasoning-strip retry ladder. Evidence:
`cli/tests/codex_oauth.rs::codex_device_login_refreshes_and_serves_chat`;
`cli/tests/codex_responses_policy.rs::{same_endpoint_model_switch_drops_foreign_reasoning,
invalid_encrypted_content_400_strips_reasoning_and_retries_once,
token_expired_401_with_cached_reasoning_strips_and_retries}`; Responses unit tests
`message_item_ids_replay_per_endpoint_and_drop_when_linked_to_reasoning`,
`reasoning_replay_requires_matching_issuer_and_model_but_keeps_legacy_items`,
`compaction_items_are_recorded_but_not_replayed_without_native_compaction`,
`xai_and_profile_reasoning_routes_shape_fields`, `first_encrypted_rung_only_strips_unverified_but_sent_items`.

Gaps: the remaining request-policy caveats in the previous section (runtime plugin callbacks,
live catalogs, Router mirror/warmer, provider-derived URLs, native Gemini/Vertex/Bedrock/Azure
adapters, default_max_tokens/fixed_temperature, aux user headers). Browser login opens the local
callback server only; interactive browser launch behavior is not exercised in CI.

### Auxiliary provider registry, key_cmd, TLS and extra_body

Sources: `agent/auxiliary_client.py`, `agent/command_token_source.py`,
`agent/auxiliary_task_config.py`, `hermes_cli/plugins_aux_tasks.py`,
`hermes_cli/config_providers.py`. Rust:
`crates/config/src/{auxiliary_task,providers}.rs`,
`crates/providers/src/{auxiliary,key_cmd,tls,custom}.rs`, callers in CLI/cron/gateway/background
review.

Ported: auxiliary route resolution for named built-in/OAuth/pool providers, custom providers with
`key_cmd` (15 s mint timeout, TTL cache, 15-min fallback, redacted errors), `extra_body`,
`ssl_ca_cert`/`ssl_verify`, `session_affinity_header`, per-model `prompt_caching`/`context_length`,
plugin auxiliary task defaults with `inherit_from` base-task inheritance gated by
`llm.allow_task_override`, and compression/background-review wiring for key_cmd/pool/affinity.
Evidence: `config/src/providers.rs::tests::reads_extra_body_tls_and_session_affinity_header`,
`providers/src/custom.rs::tests::route_carries_key_cmd_extra_body_tls_and_session_affinity`,
`providers/src/auxiliary.rs::tests::resolves_named_custom_with_extra_body_tls_and_affinity_metadata`,
`cli/tests/custom_provider.rs::{key_cmd_mints_the_bearer_and_beats_a_static_key,
custom_entry_extra_body_merges_into_request_bodies,
session_affinity_header_carries_the_conversation_id,
compression_route_can_name_a_custom_provider}`,
`cli/tests/compaction.rs::{auxiliary_compression_provider_leases_its_credential_pool,
auxiliary_compression_provider_reads_oauth_auth_state,
auxiliary_named_custom_provider_runs_key_cmd}`.

Gaps: auxiliary callers exist only for compression and background review; other upstream
auxiliary tasks and live plugin-registered tasks remain open. Local TLS tests cover config parsing
and client construction; live custom CA endpoints are not part of CI.

### Docker backend and local PTY

Sources: `terminal_backends/docker.py`, `terminal_backends/process_registry.py`,
`terminal_backends/pty_query_responder.py`. Rust: `crates/exec/src/docker.rs`,
`crates/exec/src/pty.rs`, `crates/exec/src/registry.rs`, `crates/config/src/terminal.rs`,
`crates/tools/src/terminal.rs`.

- Docker: hardened lazy long-lived container (`--cap-drop ALL`, no-new-privileges, tmpfs/resource
  limits), workspace/sandbox mounts, env forwarding/name-only filtering, network air-gap
  contradiction refusal, host-user/snap-compat/s6 image modes, reuse/restart/cleanup/orphan reaper,
  Docker/Podman runtime lookup and actionable unavailable errors. Evidence:
  `exec/src/docker.rs::tests::{finds_override_docker_over_podman_and_runtime_names,
  requirement_and_unavailable_errors_are_actionable,
  starts_hardened_container_with_mounts_env_network_and_workspace_mapping,
  network_contradiction_fails_closed_and_duplicate_none_is_emitted_once,
  security_modes_cover_host_user_snap_compat_and_s6_images,
  timeout_kills_command_and_returns_124, background_spawn_signal_kills_the_process_group,
  cleanup_honors_persist_mode_and_force_remove,
  reuse_restarts_exited_container_and_enforces_image_and_network_guards,
  container_gone_is_recreated_and_retried_once}` and terminal Docker config tests. Tests use fake
  Docker scripts, not a live daemon.
- PTY: POSIX pseudo-terminal session leader at 30x120, async master reader, stdin/resize, terminal
  query responder, PTY disable note for token-login commands and `process_manage` integration.
  Evidence: `exec/src/pty.rs::tests` and `cli/tests/terminal.rs::{pty_background_allocates_a_real_terminal_without_a_fallback_note,
  pty_is_disabled_with_upstream_note_for_token_login_commands}`.
- Gaps: SSH, Modal, Daytona and Vercel Sandbox backends; non-Unix PTY; persistent shell snapshots;
  spill files; wait notifications/watch patterns/heartbeat/`persist_on_release` and
  `processes.json` restart recovery.

### LSP diagnostics and lint tiers

Source: `agent/lsp/*`, `tools/lsp_diagnostics` and lint integration in `tools/write_file`/`patch`.
Rust: `crates/tools/src/lsp/{client,protocol,reporter,servers,service,workspace,managed_node}.rs`,
`crates/tools/src/lsp_diagnostics.rs`, `crates/tools/src/lint.rs`, `write_file.rs`, `patch.rs`,
`registry.rs`.

Ported: stdio LSP JSON-RPC framing, server registry and config-declared custom servers, workspace
root/trust/operator-root resolution, managed Node env, push/pull diagnostics formatting and
truncation, line-shift baseline filtering, `lsp_diagnostics` tool schema/invocation, and LSP
diagnostics carried in `write_file`/`patch` lint results. Evidence: `lsp/tests.rs` (14 tests
including `protocol_encodes_and_reads_content_length_frames`,
`client_gets_push_and_pull_diagnostics_over_stdio`,
`service_returns_formatted_diagnostics_and_skips_unsafe_workspaces,
silent_server_times_out_within_the_bounded_budget,
diagnostics_for_edit_filters_the_pre_edit_baseline,
lsp_diagnostics_tool_is_registered_and_returns_a_report,
write_file_and_patch_carry_lsp_diagnostics`) against `tests/fake_lsp_server.py`.
Gaps: managed Node install strategy tiers beyond the bounded env path; live servers are not
available in CI (fake server only).

### Document toolchain

Source: `tools/read_extract.py`, `tools/file_operations.py`, `tools/file_read_tracking.py`,
`tools/redact.py`, `tools/write_file.py`, `tools/search_files.py`. Rust:
`crates/tools/src/documents.rs`, `read_file.rs`, `search_files.rs`, `write_file.rs`, `patch.rs`,
`redact/text.rs`, `workspace.rs`, `workspace/read_state.rs`.

Ported: Jupyter/DOCX/XLSX/SQLite extraction, binary/document detection, secret-file and image
placeholder handling, read tracking (dedupe, stale-write protection, missing-name repair/creation
invalidation), rewrite hints, FIFO/Windows namespace path refusals, multiline/zero-match search
hints, completeness warnings and repeated-search blocking/reset. Evidence:
`tools/tests/document_toolchain.rs` (15 tests including `extract_document_bytes_refuses_unsupported_types_and_bad_sqlite,
redacts_file_read_content_and_secret_bearing_files,
not_found_cache_is_defeated_by_creation_and_writes,
missing_names_are_repaired_or_suggested,
rewrite_hint_flags_large_near_identical_overwrites,
search_supports_multiline_patterns_zero_match_hints_and_completeness,
repeated_searches_warn_then_block_and_other_tools_reset,
fifo_reads_return_a_note_without_opening_the_entry,
nt_namespace_paths_are_rejected_raw)`.
Gaps: PDF, legacy Office, ODF, RTF and EPUB anydoc conversion (`.pdf` falls through to raw read);
remaining backend-specific file behavior and broader upstream path normalization.

### Session search completion

See the updated "Session search" section above and `session_search` in TODO. #205 implemented
FTS5 ranking, adaptive/full hydration with bookends, scroll, read, lineage-scoped
search-in-session, browse, tool-call argument search, compaction-lineage visibility and derived
snippet redaction; evidence is in `crates/sqlite/src/session_search.rs` and
`crates/tools/src/session_search.rs` unit tests. Reads stay profile-local and sidecars are refused.

### Interactive slash-command remainder

Source: `hermes_cli/commands.py`, `hermes_cli/partial_compress.py`,
`agent/conversation_compression_manual.py`, `agent/context_breakdown.py`,
`hermes_cli/proxy_cli.py`, `hermes_cli/session_export.py`. Rust:
`crates/cli/src/{interactive,context_cmd,egress,manual_compress,save_transcript}.rs`,
`crates/providers/src/model.rs`, `crates/sqlite/src/lib.rs`, `crates/runtime/src/compaction.rs`.

Ported: `/model --reasoning`, `--refresh`, `--runtime`, built-in `--provider` names and custom/
built-in picker; `/status` Docker egress section; expanded `/context all` costs;
`/save` full metadata + `redact`; numeric resume picker; `/compress here|focus|--preview` with
manual history splitting and `/undo` refusal across compaction boundaries. Evidence:
`cli/tests/slash_remainder.rs::{model_reasoning_applies_during_global_and_once_and_restores,
model_picker_selects_a_custom_provider_and_builtin_provider_names_route,
model_runtime_option_and_refresh, model_runtime_enable_checks_codex_binary_and_persists,
status_reports_egress_section_only_when_enabled_or_set_up,
context_all_lists_skill_and_toolset_costs,
save_writes_full_metadata_and_force_redacts_every_field,
resume_picker_lists_sessions_and_bare_number_switches,
compress_here_and_preview_preserve_the_tail_without_model_on_preview,
compress_focus_and_preview_report_the_topic}`.

Gaps: `/model` picker/provider discovery remains bounded to the port's registry/model catalog;
no live model catalog; egress section reads local proxy config/TCP status rather than managing
proxy services.

### System prompt rebuild and tool-array pinning

Sources: `agent/prompt_builder.py`, `agent/prompt_refresh.py`,
`persistence/sqlite/_prompt_refresh.py`, `agent/conversation_loop.py`. Rust:
`crates/gateway/src/session_prompt.rs`, `crates/sqlite/src/tool_pin.rs`,
`crates/sqlite/src/prompt_refresh.rs`, `crates/tools/src/dispatcher.rs`.

Ported: reuse stored prompt when runtime identity (model/provider/session/cwd) and pending refresh
epoch match; rebuild on identity drift, operator refresh epoch and compaction boundaries; persist
the rebuilt prompt and clear/record the epoch; pin and restore the session `tools[]` array across
resume/new turns and recompute on schema drift. Evidence: `cli/tests/refresh_prompts.rs` (including
`a_refresh_rebuilds_the_prompt_once_keeps_history_and_pins_tools`,
`provider_drift_rebuilds_a_prompt_with_its_provider_trailer,
a_resumed_session_restores_pinned_tool_bytes_and_new_sessions_get_current_schemas,
warm_refresh_epoch_rebuilds_once_and_keeps_pinned_tools,
sessions_refresh_expands_unique_prefix_and_resolves_compression_tip) and
`sqlite/tests/prompt_refresh.rs`. Gaps: seeded-prompt retention path and drift log line noted in
the compaction section.

### Config gaps and layered environment

See updated "Profile configuration CLI" and "Profile credentials and environment" sections.
#224 added per-version migrations through step 56, managed-scope config/.env pins, secret
references, scalar list slots, check diagnostics, terminal env bridges, live-gateway notification
and show ordering (`cli/tests/config_cli.rs` migration/managed/secret/env-bridge tests;
`config/src/{managed,secret_refs}.rs` unit tests). #221 added `${VAR}`/`${VAR:-default}`
interpolation, `.op.env` layering, project `.env` fallback, spawn-credential precedence and
remaining env readers (`cli/tests/profile_env.rs`; `config/src/credentials.rs` unit tests).
Gaps: interactive required-key prompts, step 34 personality-catalog prompt scrub,
external/vault secret sources and managed-install service overlays.

### Imported WAL snapshots, protocol sidecars and session columns

Sources: `hermes_state.py`, `persistence/sqlite/*`, `agent/anthropic_message_convert.py`,
`agent/codex_responses_adapter.py`. Rust: `crates/sqlite/src/lib.rs`,
`crates/providers/src/model/{reasoning_replay,responses,anthropic}.rs`.

Ported: read-only WAL-mode snapshot import through immutable copy/transaction, protocol
`anthropic_content_blocks` and `codex_message_items` sidecar parsing, preservation of block/array
order and content through reasoning replay on resumed sessions, and session activity/compression
columns. Evidence: `sqlite/tests/session_import.rs` and
`cli/tests/import_reasoning_replay.rs::{anthropic_ordered_sidecar_replays_stored_block_order,
responses_replays_imported_codex_message_items_sidecar,
responses_replays_imported_encrypted_reasoning_items,
anthropic_kimi_route_replays_stored_thinking_blocks_as_is,
anthropic_deepseek_route_drops_signed_blocks_and_pads_with_reasoning,
anthropic_third_party_relay_strips_thinking,
chat_completions_pads_must_echo_routes}`. Gaps: multimodal content import, Bedrock issuer stamps,
remaining columns/sidecars and profile/config migration.

### Remaining web backends

See updated "Web tools" section. #220 ported DDGS, xAI Web Search, OpenAI-native marker, keyless
tiers/ring and managed Nous Tool Gateway (`tools/src/web/{ddgs,xai,keyless,managed}.rs`;
`web/backend_tests.rs` including `ddgs_search_posts_the_form_and_normalizes_results,
xai_search_posts_the_responses_payload_and_parses_json,
provider_tier_routes_exa_free_to_the_keyless_mcp_and_paid_requires_a_key,
keyless_ring_fails_over_on_rate_limits_and_annotates_served_by,
keyed_backend_failure_gets_a_one_shot_keyless_rescue,
managed_nous_routes_perplexity_search_and_firecrawl_extract)`.
Gaps remain `web.extract_char_limit`/`extract_timeout`, search subset toolset, HTTP interruption,
`WEB_TOOLS_DEBUG`, DNS pinning/rebinding protection, SDK-exact Exa/Parallel error wording and
netmask CIDR entries.

### Delivery ledger liveness, claims and redelivery (and cron delivery)

See updated "Delivery ledger store" section. #216 added owner liveness, dead-owner claim/adoption
sweeps, redelivery markers, flood/backoff policy, reconnect-only and dead-target filtering and
runtime sweeps (`sqlite/src/delivery_ledger.rs` tests
`crash_left_reply_is_unowned_attempting_and_idempotent`,
`recoverable_sweep_claims_dead_owner_rows`,
`recoverable_sweep_abandons_exhausted_and_filters_targets`,
`runtime_sweep_claims_due_unchanged_rows_of_this_owner`; `gateway/src/delivery.rs` tests
`send_path_degraded`/retry/dead-target and
`cron_delivery_records_full_obligations_and_retries_with_backoff`).
#230 wired cron obligations through `DeliveryRouter::deliver_cron` and settled delivery outcomes
on executions/jobs; see the cron section below. Gaps: default standalone daemon has no live
platform sender (records refusal/failure in the ledger), delivery_queue handoff and some upstream
settlement edge cases remain.

### Cron scheduler daemon, execution ledger, delivery and `cronjob_manage`

Sources: `cron/scheduler*.py`, `cron/jobs.py`, `cron/executions.py`, `cron/missed_runs.py`,
`cron/quota_hold.py`, `cron/unreachable_retry.py`, `cron/delivery_queue.py`,
`cron/delivery_outcome.py`, `gateway/delivery.py`, `gateway/delivery_ledger.py`,
`tools/cronjob_tools.py`. Rust: `crates/cli/src/{cron_scheduler,cron_script,cron_run}.rs`,
`crates/sqlite/src/cron_executions.rs`, `crates/gateway/src/delivery.rs`,
`crates/tools/src/cronjob_manage.rs`, `crates/config/src/model.rs`, `crates/cli/src/main.rs`.

Ported:
- `hermes cron daemon`: explicit opt-in flags, finite `--max-iterations`, per-profile daemon lock,
  fake clock via `--now`, durable `cron/executions.db` ledger (claimed/running/completed/failed/
  cancelled/missed/unknown, terminal immutability, 1000-row retention, missed booking, stale
  claim/execution fencing), missed/grace/catch-up/collapsed booking, prompt/script/`no_agent`
  jobs, attached skills, toolsets with interactive tools removed, redacted script output and
  credential-env stripping, delivery through the gateway ledger with retries/backoff/outcomes,
  quota-hold and unreachable ladders, live cancel/script process-group kill, SIGINT/SIGTERM and
  ESTOP/lifecycle guards, bounded single-threaded passes. Evidence:
  `cli/tests/cron_daemon.rs::{daemon_requires_explicit_opt_in_and_finite_bounds,
  bounded_fake_clock_loop_runs_due_job_once_and_records_execution_ledger,
  missed_policy_books_missed_rows_and_collapses_catch_up,
  no_agent_scripts_succeed_silence_and_fail,
  agent_jobs_load_skills_scripts_and_toolsets,
  runtime_lifecycle_guard_blocks_scripts_and_pauses_job,
  quota_hold_parks_interval_job_past_provider_window,
  unreachable_failure_uses_bounded_retry_ladder_without_spending_repeat_budget,
  outbound_delivery_refusals_are_recorded_in_gateway_ledger,
  stale_claims_and_stale_execution_rows_are_fenced,
  daemon_lock_prevents_a_second_scheduler_process,
  cron_cancel_stops_a_running_script_and_books_cancelled}` and module unit tests in
  `cron_scheduler.rs`, `cron_script.rs`, `cron_executions.rs`, `gateway/src/delivery.rs`.
- `cronjob_manage`: schema/actions create/list/update/pause/resume/remove/run/cancel, validation,
  prompt scan, jobs lock/atomic writes, skills/script/no_agent/monitor/context_from/delivery fields
  and session-context environment variables. Evidence: `tools/tests/cronjob_manage.rs` (12 tests).
- Gaps (also in `docs/cron-scheduler.md`): no live platform adapter sender for standalone daemon;
  delivery retry success does not retroactively rewrite earlier execution/job outcomes; upstream
  `delivery_queue.py` handoff/tombstones/wait timeout and `delivery_outcome.py` write-back;
  `deliver=inbox`/bot-chat/all/home-channel/media/mirror; text-based quota/unreachable
  classification; sparse quota recovery; monitor/context_from archive/model/reasoning pins refused;
  skill bundles/slash injection/usage bumps; MCP toolset merge; script managed-store bootstrap/
  env overlay/full lifecycle script walk; execution handoff adoption/canonical receipts/heartbeat/
  retention-by-finished_at; parallel workers, detached/restart-safe worker, gateway ticker/
  heartbeat/status file/logging; `cron run`/`tick` remain prompt-only.

### MCP client core, remote transports, OAuth refresh and CLI probe

Sources: `tools/mcp/*`, `hermes_cli/mcp_config.py`, `hermes_cli/subcommands/mcp.py`. Rust:
`crates/tools/src/mcp/{client,transport,oauth,config,content,schema,registry}.rs`,
`crates/tools/src/dispatcher.rs`, `crates/cli/src/{mcp_cmd,mcp_security,main}.rs`.

Ported: stdio JSON-RPC client with bounded frames/timeouts/child reaping, Streamable HTTP and
legacy HTTP+SSE transports with protocol version/`Mcp-Session-Id`, pagination and tool call
rendering, config `${VAR}`/context interpolation, enable/disabled precedence, timeouts, include/
exclude filters, schema normalization/annotation stripping/injection scanning, builtin name and
cross-server collision handling, trust-tier approval and `Tools` attachment, safe child env,
OAuth token storage/refresh (`mcp-tokens/*.json` 0600) with expiry/retry-401, TLS client certs,
proxy/NO_PROXY and strict redirect header blocking, reconnect/retry controls, and CLI
`mcp add|test|configure` live probes with tool selection and failure confirmation. Evidence:
`tools/tests/mcp_client.rs` (13 tests), `tools/tests/mcp_http.rs` (9 tests including
`streamable_http_json_sse_pagination_session_and_tool_call,
legacy_sse_transport_lists_and_calls_tools,
streamable_http_falls_back_to_sse_on_initial_400_family_rejection,
oauth_token_store_refreshes_expired_tokens_and_retries_401,
tls_client_cert_and_strict_redirect_and_proxy_validation`,
`tools/src/mcp/tests.rs` (23 config/schema/content tests), and
`cli/tests/mcp_add_remove.rs::{add_live_probe_selects_tools_and_cancel_does_not_save,
add_probe_failure_saves_disabled_only_after_confirmation,
add_rejects_invalid_remote_entries_before_probing,
test_and_configure_use_live_probe_and_exit_codes}`.
Gaps: interactive browser/device OAuth login, PKCE callback listener, dynamic client registration
and issuer binding; sampling/elicitation; resources/prompts/utility tools; schema caching;
long-lived background multi-server supervision; `mcp catalog|install|picker|login|reauth` and
`--preset`; CLI OAuth token cleanup on remove; live OAuth/gateway integration beyond stored-token
refresh.

### Bounded plugin host and external Python worker

See `crates/tools/src/plugins/GAPS.md` for the authoritative contract. Source: `hermes_cli/plugins*.py`,
`plugin_host*.py`, plugin manifest/capability/event modules. Rust:
`crates/tools/src/plugins/{host,manifest,worker,worker_entry.py,mod,tests}.rs`,
`crates/tools/src/dispatcher.rs`, `crates/cli/src/main.rs`.

Ported: profile plugin discovery (`plugin.yaml`/`plugin.yml`/`plugin.json`, category level,
aliases), manifest validation/warnings, `plugins.enabled`/`disabled` selection, advisory
`requires_plugins` ordering, `plugins.isolation: host`-only external Python worker with launcher
prefix, bounded newline JSON protocol v1 `hello`/timeouts/cancel/restart budget, fail-closed child
env with manifest-declared secrets from profile `.env`, PluginContext bridge for
tools/hooks/unload/metadata and signature-adapted/async callbacks, tool registration policy
(provider-safe names, builtin reservation/override capability/allowlist/collision/effect/trust/
approval), `PluginTool` attach to `Tools`, and fail-closed `pre_tool_call` observer hook dispatch.
Evidence: `tools/tests/plugins_host.rs` (14 tests including
`sample_plugin_loads_registers_hooks_and_dispatches_through_tools,
plugin_tool_allowlist_override_capability_and_trust_policy,
worker_env_is_fail_closed_and_receives_only_declared_credentials,
worker_handshake_rejects_wrong_protocol_and_times_out,
worker_load_timeout_terminates_stalled_worker,
worker_tool_timeout_terminates_stalled_worker_and_bounds_restarts,
worker_crash_restarts_and_reloads_plugins,
hook_failures_are_isolated_and_pre_tool_call_fails_closed,
plugins_load_in_dependency_order_and_bad_manifests_are_isolated,
workspace_and_config_are_never_exposed_through_worker_env)`.

Gaps (crates/tools/src/plugins/GAPS.md): no in-process Python plugins (`in_process` does not
execute Python); no entry-point/project plugin discovery; no nested `ctx.dispatch_tool`,
host-owned LLM/state/event facades/provider object proxies/class adaptation/`spawn_task`; missing
PluginContext registration surfaces (skills, slash/CLI commands, middleware, prompt sections,
session env, redaction, locales, event bus, aux tasks, provider registrars, dashboard APIs,
`call_mcp`, message injection, cards/approval transports); turn-loop hook calls not integrated
beyond plugin tools; no dependency install/package manager/install-update-catalog-doctor CLI,
provenance/capability consent/managed overlay; runtime version/python dependency gates not
enforced; no OS sandbox/process-group termination; timeout disable semantics fall back to bounded
defaults; CLI presentation unchanged; result normalization bounded only.

### TUI JSON-RPC gateway core and Ratatui TUI

Authoritative gap lists: `crates/rpc/GAPS.md`, `crates/tui/GAPS.md`. Sources: `tui_gateway/`,
`ui-tui/`. Rust: `crates/rpc/src/*` and `crates/tui/src/*`.

- `hermes-rpc` (#226): JSON-RPC 2.0 envelopes/error codes/unknown-method copy, contract key
  validation (`4000` version skew), stdio + loopback/WebSocket transports, `gateway.ready`,
  heartbeat/ping, bounded outbound mailbox/frame sizes, per-session monotonic `seq` and bounded
  replay ring matching upstream limits, implemented methods (ping/gateway.capabilities/
  client.capabilities/session.create/list/resume/status/interrupt/steer/close/delete/
  active_list/events.since/events.stats/prompt.submit), chat event frames, and
  `ProfileBackend` driving the runtime turn loop/SQLite/provider/tools. Evidence:
  `crates/rpc/tests/gateway.rs` (5 integration suites including
  `stdio_framing_handshake_ping_notifications_and_errors,
  websocket_loopback_handshake_ping_and_notifications,
  websocket_chat_streams_runtime_fixture_and_replays_events,
  websocket_chat_stop_steer_busy_and_idempotency,
  direct_dispatch_errors_and_fixture_turn_replay)`.
  Gaps: one profile per server (`profile` accepted not routed), no auth/tickets/subprotocol/
  server→client requests (approval/clarify/sudo fail closed through unattended decisions; TUI
  prompt cards only exercised by fake gateway), session.create seed/branching rejected and extras
  ignored, session.list/resume snapshot simplifications, busy prompt.submit 4009, tool event
  payloads limited to call id/name, session.delete SQLite-only, bounded session.status, simplified
  prompt identity, empty skin/change_events false; ~131 upstream methods unported (listed in
  GAPS.md).
- `hermes-tui` (#229): attach via ws URL/`HERMES_TUI_GATEWAY_URL`, stdio command/stdio,
  `--profile-root` in-process server; transcript/streaming/tool rows, multi-line composer,
  slash palette and local sessions/new/clear/resume/status/stop, busy local queue, server-request
  prompt cards with responses/cancel, bounded reconnect/resume recovery/replay. Evidence:
  `crates/tui/tests/app_tests.rs` (13 state-machine/TestBackend tests) and
  `crates/tui/tests/loopback.rs` (5 loopback/stdio/ws/request/reconnect tests).
  Gaps: no Ink reconciler/mouse/paste/hyperlinks/selection/clipboard, theming/skin/i18n,
  markdown/ANSI/syntax/images/attachments, full slash catalog/completions, model picker,
  subagent roster/todo/activity/status widgets, queue editing, shell/slash fallthrough RPCs,
  session picker extras, prompt/vault extras, shared gateway owner/tickets/respawn, and single
  focused-session simplifications (full list in crates/tui/GAPS.md).

### Gateway API sessions/jobs/capabilities/rooms and Responses routes

Sources: `gateway/platforms/api_server.py`, `api_server_openai_routes.py`,
`api_server_room_grants.py`, `api_server_response_store.py`; `hermes_cli/dashboard_auth/*`.
Rust: `crates/gateway/src/api_server/{mod,sessions,cron_api,rooms,responses,approval,runs}.rs`,
`crates/sqlite/src/{session_resources,hosted_rooms,response_store,run_idempotency}.rs`,
`crates/tools/src/cronjob_manage.rs`.

Ported:
- #236: `/v1/capabilities`, `/api/sessions` create/list/get/patch/delete/messages/fork/chat/
  chat-stream/model-lock with session-resource store, deleted-id fence/tombstone, title rules,
  model-lock persistence and sync/SSE chat; `/api/jobs` CRUD/pause/resume/run and `/api/cron/fire`
  Chronos asymmetric-JWT webhook with ESTOP/dedupe; `/v1/room-members/*` invitations, capabilities,
  refresh, revoke, run-close with HMAC-signed scoped grants, shared-state reservations/revocation
  and scoped run dispatch; `/p/<profile>/` prefix handling. Evidence:
  `crates/gateway/src/api_server/surface_tests.rs` (11 tests including
  `capabilities_requires_auth_and_advertises_surface,
  sessions_crud_messages_fork_and_deleted_id_fence,
  profile_prefix_serves_owning_profile_and_rejects_foreign_prefix,
  cron_jobs_crud_validation_and_auth,
  cron_fire_authenticates_by_own_token_and_fails_closed,
  cron_fire_verifies_jwt_dedupes_fire_at_and_honours_estop,
  room_grants_invite_capabilities_refresh_revoke_and_fail_closed,
  room_dispatch_requires_grant_and_is_scoped_on_runs,
  room_dispatch_grants_run_scope_status_and_close,
  session_chat_model_lock_and_idempotency_replay,
  session_chat_stream_emits_ordered_events_and_done)`.
- #223: `/v1/responses` buffered/SSE, `GET`/`DELETE /v1/responses/{id}`, durable
  `response_store.db` LRU snapshots/conversation pointers/keyed idempotency,
  `previous_response_id` chaining/inherited instructions, streamed approval registry wiring and
  `/p/<profile>/` prefix. Evidence: `cli/tests/gateway_responses.rs` (6 tests).
- #202: durable run event log/replay after restart, retention/ack horizons, `resolve_all` alias,
  shared cap across runs/chat/Responses and room-grant run scope. Evidence:
  `cli/tests/gateway_runs.rs` (24 tests including `durable_run_events_replay_after_a_restart,
  approval_resolve_all_accepts_the_alias_and_answers_count,
  chat_completions_turns_share_the_concurrent_run_cap,
  a_settled_keyed_run_replays_with_its_record_after_a_restart,
  a_graceful_shutdown_interrupts_unfinished_runs_durably`) and `sqlite/src/run_idempotency.rs`
  tests.
- #236/#223 gaps: ES JWT algorithms for Chronos fire; full hosted-room driver/log; session
  authority behind clarify/resolve-unknown still answers the authority-less 409 refusal; some
  session/chat/Responses surface caveats (route overrides/reasoning/service tier, approvals UI,
  canonical admission settlement, message projection/listing approximations) remain recorded in
  `crates/gateway/DASHBOARD_PARITY.md` and module comments.

### Web dashboard auth, API, embedded client and SSE chat

See `crates/gateway/DASHBOARD_PARITY.md` for the authoritative contract. Sources:
`hermes_cli/web_routers/*`, `hermes_cli/dashboard_auth/*`, `web/src/*`. Rust:
`crates/gateway/src/api_server/dashboard/*` (plus assets), shared API routes in
`api_server/mod.rs`/`sessions.rs`, `crates/tools/src/skills_list.rs`.

Ported: fail-closed dashboard gate with upstream public-path allowlist; `HERMES_DASHBOARD_SESSION_TOKEN`
(literal/file:/minted) bearer/header/cookie auth, constant-time comparison, login-minted 12h
sessions/logout; `HttpOnly`/`SameSite=Lax`/`Secure`+`__Host-` cookies, Origin/`Sec-Fetch-Site`
CSRF checks, host header guard, CSP/security headers; login/password-login/logout/providers/me/
ws-ticket routes; `/api/health`, `/api/status`, `/api/config` redacted, defaults/schema,
`/api/env` masked catalog, `/api/model/{info,options,recommended-default}` plus `/api/providers`/
`/api/models`, dashboard themes/plugins read-only, toolsets/terminal backends/skills/content
read-only; sessions list/stats/messages and SSE chat; embedded HTML/CSS/JS client with token
login/status/session browser/SSE chat/models/config/tools/skills. Evidence:
`cli/tests/gateway_dashboard.rs::{dashboard_auth_denials_public_paths_assets_and_status,
dashboard_cookie_login_csrf_origin_and_logout,
dashboard_endpoints_shapes_redaction_sessions_and_chat_streaming,
dashboard_public_bind_reports_auth_required_and_withholds_host_detail}`.

Gaps (full list in DASHBOARD_PARITY.md): single deployment-token provider (no OAuth/OIDC/PKCE/
multi-user/plugin auth providers); no WS chat/pub/events/PTY/console routes (ws-tickets minted but
unconsumed); one profile per listener (no `?profile=`); read-only config/env/tools/skills; no
session create/fork/delete/rename/archive/search/timeline/export/bulk routes beyond gateway
sessions API (dashboard doc was written pre-#236; gateway API now owns those routes when API auth
is used); message projection/listing approximations; no live model probes/pricing/model assignment
writes; no dashboard plugins/themes/assets/hub and many other web routers/SPA features.

### Discord and Slack platform adapters and extensions

See `docs/parity/PLATFORM_EXTENSIONS_GAPS.md` and module headers. Sources: `plugins/platforms/{discord,slack}/`,
`gateway/platforms/media.py`/media policy. Rust: `crates/gateway/src/{discord,slack}.rs`,
`discord/{interactions,tests}.rs`, `slack/{block_kit,interactions,tests}.rs`, `media.rs`,
`platform.rs`, `registry.rs`, `router.rs`, `serve.rs`, `settings.rs`.

Ported: shared media layer (profile cache writer, content-addressed dedupe, MIME/size caps, SSRF
and redirect checks, Slack CDN allowlist, credential stripping, bounded retries) and outbound
media policy validation. Discord core (#201): Gateway v10 WS Hello/Identify/Resume/heartbeats/
READY/dispatch, reconnect/backoff/dedupe, DM/guild/thread normalization, mention/channel/role
gating, reply references/attachments, REST send chunking/allowed_mentions/429 retry-free reference
fallback, typing/chat info; extensions (#234): multipart uploads, authenticated inbound download
cache, edits/overflow split/draft streaming, reactions/lifecycle hooks, approval/slash-confirm/
clarify components, slash/component interactions and authz helpers, thread participation mention
gating. Slack core (#206): Socket Mode app token/WS ack/normalization/reconnect, Web API
`chat.postMessage` with mrkdwn conversion/chunking/thread/unfurl/edit/reactions/conversations
open/assistant status; extensions (#234): Block Kit renderer/sanitizer/fallback, approval/clarify/
slash-confirm cards, block-action/slash envelopes + allowlist authorization, native streaming
drafts, reactions/lifecycle, inbound file download/cache, external multipart upload, forwarded
messages and reaction-trigger synthetic events. Evidence: `discord/tests.rs` (14 tests including
`messages_normalize_dms_guilds_threads_and_replies,
platform_filters_mentions_channels_bots_and_duplicates,
connect_uses_the_token_and_send_typing_chat_info_work_against_rest,
streaming_drafts_edit_in_place_seal_final_and_split_overflow_edits,
reactions_processing_lifecycle_and_disabled_flag,
media_upload_enforces_policy_and_inbound_cache_blocks_ssrf,
interaction_envelopes_authorize_slash_and_components_record_decisions`); `slack/tests.rs` (21 tests
including `block_kit_renderer_and_sanitizer_cover_lists_tables_mentions_and_limits,
native_streaming_drafts_append_delta_strip_cursor_seal_and_recover,
media_upload_enforces_policy_and_supports_external_upload_flow,
inbound_media_files_cache_when_allowed_and_deny_ssrf_by_default,
interactive_blocks_authorize_slash_confirms_clarify_and_slash_envelopes,
forwarded_messages_and_reaction_triggers_are_projected`); `media.rs` policy unit tests.

Gaps: Discord auto-threading/thread naming/history backfill/forum/voice/username-to-ID allowlist/
allow_bots and bot-loop guard/command registry/proxies/liveness watchdog/recovery ledger/full
approval requester binding; Slack model-picker/vault actions/thread hydration/thread-root
media/assistant lifecycle/multiple workspaces/proxies/app-token lock/stream-finalize word-boundary
edge; shared media DNS pinning/magic-byte transcoding/voice clips/Docker path translation/remote
sandbox and connector downloads; interaction decisions are recorded locally and not yet bound to
live gateway approval/clarify/slash-confirm waiters.

### `execute_code` local session kernel and tool RPC

Sources: `tools/code_execution_tool.py`, `tools/code_kernel.py`, `tools/code_execution_env.py`,
`tools/code_execution_rpc.py`. Rust: `crates/tools/src/execute_code.rs`,
`crates/exec/src/code.rs`, `crates/config/src/code_execution.rs`,
`crates/tools/src/{dispatcher,terminal}.rs`, CLI/gateway wiring.

Ported: schema listing enabled sandbox tools/cwd sentence, one-shot whole-script approval and
invalid/refused preflight, persistent local Python child per `(owner, mode, interpreter, cwd,
sandbox tools)` with reset/timeout/state-loss handling, stdout/stderr capture caps, redacted spill
under `cache/exec`, `hermes_tools` RPC bridge over loopback TCP with constant-time token, allowed
tool intersection, per-cell call budget, blocked background terminal params, tool error reporting
and env scrub; project/strict modes and all `code_execution.*` config values wired. Evidence:
`tools/tests/execute_code.rs` (6 tests including
`schema_registry_toolset_and_effect_metadata,
prepare_and_approval_metadata_follow_the_script_gate,
real_python_persists_state_resets_and_streams_output,
real_python_rpc_bridge_writes_and_reads_workspace_files,
project_mode_runs_in_the_workspace_and_scrubs_secrets,
fake_python_path_reports_a_structured_backend_error)` and
`cli/tests/execute_code.rs` (5 tests including
`approved_execute_code_runs_python_in_the_workspace,
configured_timeout_kills_the_kernel_and_reports_state_loss,
rpc_tool_errors_and_tool_calls_are_reported_in_the_cli_envelope,
interactive_cli_prompts_for_the_whole_script)`; these require a Python executable and skip/fail
bounded accordingly.

Gaps (module docs): remote Docker/SSH/Modal/Daytona/Vercel sandbox backends and file-RPC transport;
gateway-lifecycle AST guard; stale-module warnings; interrupted-cell signalling; runner-side
>1 MB stdout spill; Windows parent-process watchdog/process-tree teardown; full env-passthrough
scope resolution.

### Bounded subagent runtime and `delegate_task`

Sources: `tools/delegate_task_tool.py`, `tools/delegate_tool_tasks.py`,
`agent/subagents/{spawn,output_schema,config}.py`. Rust: `crates/runtime/src/subagent.rs`,
`crates/tools/src/{delegate_task,delegation}.rs`, `crates/providers/src/delegation.rs`,
`crates/config/src/delegation.rs`, `crates/cli/src/{main,interactive,tools_cmd}.rs`,
`crates/gateway/src/api_server/mod.rs`, `crates/sqlite/src/lib.rs`.

Ported: joined synchronous `delegate_task` spawn batches with task/context/output_schema/images/
group normalization and validation errors; depth/concurrency/iteration/child-timeout/summary-char
limits; parallel children joined in order; scoped child toolsets (delegation/clarify/memory/cronjob
blocked, orchestrator depth rules), workspace view, own durable SQLite session and parent lineage/
model metadata; route inheritance or `delegation.*` route overrides; output-schema validation with
one bounded correction retry and raw-summary preservation; summary spilling; CLI/gateway host
installation; `delegation` toolset/tool registry exposure. Evidence:
`runtime/tests/subagent.rs` (10 tests including
`joined_results_are_sorted_and_delegation_context_is_bounded,
depth_and_concurrency_limits_fail_before_spawning,
parallel_children_run_concurrently,
max_iterations_bounds_a_child_tool_loop,
cancellation_and_timeout_produce_interrupted_and_timeout_entries,
output_schema_retries_once_and_validates,
invalid_schema_keeps_raw_summary_and_reports_errors,
over_budget_summary_is_trimmed_and_spilled,
spawn_errors_become_error_entries, leaf_prompt_has_no_delegation_capability)` and
`cli/tests/delegation.rs` (10 tests including
`delegated_child_gets_scoped_tools_summary_and_lineage,
delegation_route_override_sets_child_model_and_inheritance_keeps_parent,
delegation_model_config_overrides_child_model,
output_schema_retries_once_in_the_child_conversation,
batch_runs_per_task_scripts_and_preserves_order,
nested_orchestrator_children_respect_max_spawn_depth_and_lineage,
invalid_delegate_calls_return_upstream_errors,
explicit_delegation_endpoint_receives_child_turn_on_override_route)`.

Gaps: only `action='spawn'`; upstream background/independent-completion delivery,
`list`/`steer`/`stop`/`continue` live controls, subagent RPC roster/tail events, resumable/
auto-resume delegation and full agent-init inheritance knobs (e.g. MCP inheritance/prefix stagger)
are not ported; plugin delegation backends are not loaded.

### Packaging operations: backup/restore, uninstall, update, verify and security audit

See `docs/parity/PACKAGING_OPERATIONS_PARITY.md` for the authoritative contract. Sources:
`hermes_cli/{backup,backup_restore,backup_atomic,backup_integrity,backup_archive,archive_safe}.py`,
`hermes_cli/subcommands/{backup,import_cmd,uninstall,update,verify,security}.py`,
`hermes_cli/{uninstall,data_cleanup,update_cmd,steward,_install_repair,_update_takeover,verify_cmd,security_audit}.py`,
`agent/verify/*`. Rust: `crates/cli/src/{backup_archive,backup_cmd,uninstall_cmd,update_cmd,verify_cmd,security_cmd,completion}.rs`,
`crates/cli/src/main.rs`.

Ported:
- Full backup/restore (`backup_archive.rs`, `backup_cmd.rs`): ZIP reader/writer with CRC-32,
  SHA-256 manifest validation, safe paths, SQLite `VACUUM INTO`/integrity checks, upstream
  exclusions, atomic publish, default-name pruning, `import`/`restore` dry-run/confirm/force,
  runtime-state skipping, 0600 secret restore and rollback journal. Evidence:
  `cli/tests/backup_cli.rs` (7 tests including
  `full_backup_and_restore_round_trip_skips_runtime_state_and_excluded_trees,
  restore_rejects_tampered_manifest_sqlite_traversal_and_corrupt_archives,
  restore_failure_rolls_back_previously_published_files,
  full_backup_prunes_only_default_named_zips)`.
- Uninstall safety/plans (`uninstall_cmd.rs`): Hermes-home proof, path/link/user-home guards,
  `--data` vs `--full`, named-profile preservation/`--remove-profiles`, `--dry-run`, typed
  confirmation/menu, `--gui-summary`/`--gui` no-GUI. Evidence: `cli/tests/uninstall_cli.rs`
  (5 tests).
- Update verification (`update_cmd.rs`): local/HTTP metadata source (`--metadata`/
  `HERMES_UPDATE_METADATA_URL`), platform/channel artifact selection, `--check/--plan/--verify/
  --dry-run`, size/SHA-256 validation, atomic replace with `.pre-update` backup, confirmation and
  unsafe target refusal. Evidence: `cli/tests/update_cli.rs` (3 loopback/offline tests).
- Verify (`verify_cmd.rs`): recipe detection/save/load (Node/Python/Go/Rust/Java/Gradle/Make/
  docker-compose), phases/timeouts/readiness/JSON/human/exit codes, compose guard and process
  teardown. Evidence: `cli/tests/verify_cli.rs` (5 tests).
- Security audit (`security_cmd.rs`): pinned plugin requirements/MCP npx-uvx discovery, OSV batch/
  detail queries (loopback override env), severity failure threshold, JSON/human report and skip
  flags. Evidence: `cli/tests/security_cli.rs` (2 loopback tests).
- Gaps (docs/parity/PACKAGING_OPERATIONS_PARITY.md): manifestless/common-prefix upstream ZIPs, memory-provider
  paths, ZIP64/in-memory archive bounds, `.backup.lock`, empty dirs/symlinks/mode bits, live
  gateway/OAuth-grant/SQLite-holder restore and `--keep-host`; OS wrapper/PATH/service/GUI/legacy
  uninstall cleanup and `--mode`; upstream release/git/fleet update protocol, signatures, config
  migration prompts, service restarts; `detect_project_facts`/evidence ledger/streaming verify
  output/Windows teardown; Python venv scan no-op in standalone binary, sequential OSV lookups
  and heuristic pyproject pin parsing. No live installer/release/documentation/eval packaging is
  ported by this slice.

### Approval command-position guards, scan-incomplete verdicts and redaction passes

See updated "Approvals suggest/test..." section above. #225 added the quote-aware shell scanner
(`crates/tools/src/terminal/shell.rs`), full sudo-stdin command-position walk, heredoc/eval deny
projections and parser-budget `scan_incomplete` verdict, and the remaining `redact/text.rs`
assignment/key/URL/form-body passes (`cli/tests/approvals_test.rs::{sudo_stdin_guard_and_user_deny_rules_block_before_the_bypass,
deny_projections_follow_eval_env_split_quotes_and_data_boundaries,
deny_and_sudo_walks_refuse_unreadable_carrier_chains,
parser_budget_scan_incomplete_verdicts_follow_upstream}`; `terminal.rs` approval tests). Remaining
gaps: vault/secret-source registries, control-character-split tokens, Webapp/Signal passes,
file-mode distinctions, Telegram escape boundaries, Azure `AccountKey` and secret-reader/Helm
reference forms.


## Reconciliation through `dev/port` at `5b80529` (#352)

This section reconciles the merged feature work after the `6acfe13` reconciliation through
`dev/port` tip `5b80529` (#352), against the pinned upstream
`403e21026342e4fb5856fee10926213e10b9e678`. It covers the 115 merged feature commits after
#238. The source of record for each slice is the linked `docs/parity/*.md` document; this
section records the merged contract, main evidence, and remaining gaps. The detailed
instruction checklist and inventory statuses live in [TODO.md](TODO.md) and
[inventory.md](inventory.md).

### Providers, catalogs, pricing and usage

- **Native provider adapters** (#245): AWS Bedrock Converse/ConverseStream (SigV4, profiles,
  credential_process, STS/ECS/IMDS, eventstream), Google Gemini/Vertex generateContent
  (API key/ADC/service-account JWT/metadata token, thought signatures, schema translation),
  Azure Foundry (API-key/Entra deployments, legacy paths, Responses upgrade). Evidence:
  `crates/providers/src/native/{aws,google,azure}.rs`, `crates/cli/tests/native_providers.rs`.
  Gaps: web identity/SSO/Bedrock prompt cache/reasoning tail, Vertex workload identity/401
  refresh/long-decode, Azure cert/certificate/broker sources and setup discovery
  (`docs/parity/NATIVE_PROVIDER_ADAPTERS_PARITY.md`).
- **Provider auth completion** (#244/#278): Nous shared store/singleton import/refresh,
  Codex device + loopback-PKCE OAuth/CLI token import/self-heal/stored-token routing,
  xAI/MiniMax/Qwen/OpenRouter OAuth, Claude Code ambient status, custom/OAuth main routes.
  Evidence: `crates/providers/src/oauth/{nous,codex,xai,minimax,qwen,openrouter}.rs`,
  `crates/cli/tests/provider_auth_{completion,catalogs}.rs`. Gaps: cross-process locks/fork
  heal, Nous invoke-JWT/guest/free-tier/billing, Codex app-server/quota, Claude Code
  write-through, plugin OAuth, Z.ai probing, env/singleton pool seeding beyond OAuth
  singletons (`docs/parity/PROVIDER_AUTH_COMPLETION_PARITY.md`).
- **Catalog, pricing, usage and picker depth** (#301/#321/#337/#298): offline/live models.dev
  and manifest SWR caches with TTL/backoff, provider catalog metadata/pricing/capability/
  pool/usage summaries, actual cost capture, live pricing fetchers/prewarm, auxiliary usage
  rows, legacy `session_model_usage` seed, interactive `hermes model`/MoA/fallback pickers.
  Evidence: `crates/providers/src/{catalog_manifest,models_dev,live_pricing,live_catalog,usage_windows}.rs`,
  `crates/runtime/src/pricing.rs`, `crates/cli/tests/{model_cli,interactive_pickers,usage_accounting}.rs`
  and `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`. Gaps: models.dev
  implicit remote dial/cross-process cache locks, router disk mirror/org policy, provider cost
  APIs/OpenRouter generation reconciliation, remaining auxiliary-task usage rows, dynamic
  plugin tasks, MoA traces/privacy filter, live custom-endpoint `/v1/models` probing and
  provider OAuth start/submit/guest edges (`docs/parity/MODEL_CATALOG_DEPTH_PARITY.md`,
  `MODEL_PRICING_USAGE_DEPTH_PARITY.md`, `INTERACTIVE_PICKERS_PARITY.md`).

### Dashboard, gateway API, auth, PTY and WebSocket clients

- **Dashboard auth/OIDC/native PKCE/WS tickets** (#246/#336): fail-closed gate, deployment
  token/`file:`/cookie auth, CSRF/host guard/security headers, self-hosted OIDC discovery +
  S256 PKCE + nonce/JWKS/userinfo + refresh/revocation + callback replay cache, RFC 8252
  native authorize/token/refresh, ws-tickets, logout revocation/cookie-expiry reaping and
  session epochs. Evidence: `crates/gateway/src/api_server/dashboard/{mod,oidc,ws,scope}.rs`
  and `crates/cli/tests/gateway_dashboard.rs`. Gaps: multi-provider registry/portal flow,
  Webapp credential-generation rotation, refresh single-flight, ES512/P-521, host-terminal/
  audio sockets (`docs/parity/DASHBOARD_PTY_RELAY_PARITY.md`).
- **Dashboard API/routes** (#246/#275/#284/#291/#296/#306/#310/#311/#328/#336/#351/#352):
  sessions search/timeline/messages-around/import/prune/bulk/empty/receipt/mutation-snapshot/
  latest-descendant/export/status, chat runtime SSE events/approval/clarify/durable runs/
  idempotency/model locks, config/env read-write/reveal, models/providers admin/OAuth/custom
  endpoints, tools/skills/toggles/locks/trust/taps, profiles create/clone/active/rename/delete/
  soul/description/export/import/desktop-overlay, memory provider setup/config/OAuth seams,
  webhook subscriptions, ops/doctor/dump/security-audit/prompt-size/config-migrate/checkpoints/
  debug-info, logs viewer, insights/analytics, read-only git routes, security/egress status,
  browser/CUA admin status, ACP relay snapshot, vault/items/sources/preview-fill. Evidence:
  `crates/gateway/src/api_server/dashboard/*` tests and `docs/parity/DASHBOARD_CHAT_RUNTIME_PARITY.md`,
  `MEMORY_PROVIDERS_PARITY.md`. Gaps: 227 upstream routes remain none (files/uploads 21,
  local_models 18, ops 17, dashboard_ui 16, status/curator/learning 14, cron UI 13, messaging
  onboarding/relay 17, git mutations 12, audio 10, skills hub REST 9, MCP non-OAuth CRUD 8,
  profile session tree 8, gateway-connections/reach 14, actions/backend-migration/transfer 14,
  tools config/models/post-setup 7, webapp/webapp_access 10, delegation/desktop_plugins/
  shared_metrics/ui_preferences/uploads/display 14, analytics/web-dashboard/api-server/webhook
  5); embedded UI remains a lightweight vanilla SPA.
- **WebSocket chat/PTY/console/pub-events/ACP** (#246/#296/#304/#314/#336): ticket/session
  scoped `/api/ws`, `/api/pty` keep-alive registry/replay/reaping/resize/workspace cwd,
  curated `/api/console`, `/api/pub` + `/api/events` relay seam, `/api/acp` multi-viewer
  permission quorum/replay-gap. Evidence: `dashboard/{ws,pty,console,event_relay,acp}.rs`,
  `crates/acp/tests/{relay,permission_quorum,slash_config}.rs`. Gaps: host-terminal/audio
  sockets, Node TUI spawn from PTY, full console CLI family, cross-gateway network relay,
  Windows ancestor scan, upstream `GatewayACPAgent` RPC projection.
- **Gateway API/router/approval/continuity** (#250/#267/#282/#288/#304/#314/#317):
  API server capability/health/skills/toolsets/profile prefix/ES JWKS cron fire/drain gates,
  router slash commands, reply/media context, idle/daily reset policy, `sessions.json`
  migration, durable admission FIFO, bot-loop guard/`*_ALLOW_BOTS`, home-channel owner notices,
  session continuity/drain/steer recovery, shared approval authority/live waiters/cards,
  gateway clarify transport/live messaging turn bridge, hosted RoomLink controls/ACP relay
  and session authority depth. Evidence: `crates/gateway/src/router.rs` tests,
  `api_server/{surface_tests,runs,sessions,responses}.rs`, `crates/cli/tests/gateway_*.rs`.
  Gaps: durable approval queue/coalescing/approval_actor admin and reaction approvals, full
  hosted-room service worker/lease keeper/replication/peer HTTP, durable gateway admission
  receipts/restart state, remaining router slash commands/media/approval parity
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`, `PLATFORM_MESSAGING_PARITY_NOTES.md`,
  `crates/gateway/DASHBOARD_PARITY.md`).

### Messaging adapters and platform extensions

- **New and deepened adapters** (#242/#251/#256/#274/#282/#300/#323/#332/#347): WhatsApp
  Cloud, Signal (JSON-RPC/SSE/rate-limit), Matrix (text/media/HTML), Mattermost, Teams, Email
  (IMAP/SMTP + MIME/attachments/routing), SMS (Twilio webhook/signatures), IRC, Google Chat
  and ntfy; Telegram polling+webhook/watchdog/albums/format/callbacks; Discord and Slack
  recovery/liveness/forum/commands/interactions/media/voice/audio/workspaces/model-picker/
  token locks/DNS-pinned media/Docker paths/transcoding. Evidence:
  `crates/gateway/src/<platform>*.rs` tests, `crates/gateway/src/media*`,
  `docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`, `PLATFORM_EXTENSIONS_GAPS.md`,
  `WEBHOOK_EMAIL_SMS_PARITY_NOTES.md`. Gaps: WhatsApp bridge, LINE, SIMPLEX, BlueBubbles,
  Buzz, Photon, Raft, A2A and MS Graph unported; per-adapter gaps (Telegram edited/reaction
  triggers/rich formatting/topic pruning, Matrix E2EE, Signal daemon jitter/AAC, WhatsApp
  groups/templates/voice, Google Chat Pub/Sub/upload, Teams Graph meeting writer, IRC live TLS,
  ntfy standalone sender, Discord/Slack voice/approval/slash/permission/multi-workspace edges,
  live sender bridges).

### Skills Hub, curator and plugin system

- **Skills Hub and curator** (#281/#303/#322/#344): remote adapters (official/GitHub/ClawHub/
  skills.sh/URL, Hermes index, LobeHub, browse.sh, well-known), credential chain/PAT/gh/GitHub
  App, retry/backoff/disk caches, install/update/audit/uninstall/check/bundled sync,
  project-local trusted skills, view dedup/file-tool lock guards, curator guards/scanner/
  linter/ledgers/usage/external roots/backups/prune/rollback/auxiliary runner and CLI
  (`hermes curator`/`hermes skills`). Evidence: `crates/tools/src/skills_hub/*`,
  `crates/tools/src/curator_runner.rs`, `crates/cli/tests/{skills_hub_remote,skills_curator}.rs`,
  `crates/tools/tests/{skills_hub_remote,skills_project_lock}.rs`. Gaps: publish/snapshot/
  config/browse CLI, some adapter rate-limit budgets/caches/enrichment concurrency, skill_view
  spill-preview release hook/remote session cwd pinning, curator background async execution,
  plugin skill provenance edge (`docs/parity/SKILLS_CURATOR_GUARD_PARITY.md`,
  `SKILLS_REMOTE_PROJECT_PARITY.md`).
- **Plugin host and CLI** (#270/#299/#324/#348/#349): project/entry-point plugin discovery
  seams, manifest platform gating, shared `ProfileHookRuntime` + shell hooks, turn/gateway/
  RPC/ACP lifecycle hooks, nested `ctx.dispatch_tool`/`get_config` host requests, middleware/
  commands/skills/providers/prompt sections/auxiliary tasks/redaction patterns, plugin CLI
  install/update/update-all/search/browse/info/doctor/validate/adopt/trust-update-url/pack/
  check-updates/catalog cache/self-clone/archive/digest feeds/rollback-safe publication, and
  scanner/audit depth. Evidence: `crates/tools/src/plugins/*` tests,
  `crates/cli/tests/{plugins_cli,plugins_cli_depth,plugin_hooks_runtime}.rs`,
  `crates/tools/tests/{plugins_host,plugins_hooks_lifecycle}.rs`,
  `crates/rpc/tests/plugin_lifecycle.rs`,
  `crates/gateway/src/api_server/plugin_hooks_tests.rs`. Gaps: in-process Python plugins,
  Python dependency installation/admission/`pm`, object-taking provider/context APIs,
  `ctx.state`/`ctx.llm`/session RPC/spawn_task/call_mcp/cards, OS sandbox/process-group
  isolation, timeout disable semantics, true Python AST scanners, some CLI presentation and
  hook coverage (`crates/tools/src/plugins/GAPS.md`, `PLUGINS_CLI_PARITY.md`).

### Cron, terminal and process runtime

- **Cron worker/scheduler/ticker** (#283/#320/#330/#345): detached delivery-drain worker,
  managed-store script bootstrap, ticker roster/stale-yield, multi-profile gateway ticker,
  queue-only drain, archive retention, script timeout overlay, incident alerts/warning policy/
  agent.log, execution ledger claims/fencing, retry/backoff/quota/unreachable ladders,
  delivery handoff/ledger settlement. Evidence: `crates/cli/tests/{cron_daemon,cron_tick,
  cron_edit_job,cron_status}.rs`, `crates/cli/src/cron_*` tests,
  `docs/parity/CRON_DAEMON_DELIVERY_PARITY.md`. Gaps: errors.log sink, broader warning gates,
  hot-serve profile reservations, external restart-safe job worker/handoff/heartbeat, Windows
  managed-store overlay, secret-scope hydration, standalone sender/settlement edges, cron
  providers, MCP toolset merge in one-shot paths.
- **Terminal backends/SSH/sync/shell/process** (#280/#307/#318/#340/#350): SSH
  ControlMaster/options/cwd/remote-home/scp/tar sync, profile file sync, shell state and
  secret handoff, durable session cwd, output logs/receipts, process notifications/watch/
  heartbeat/persist_on_release/`processes.json` recovery, requirements/diagnostics, startup
  notices and verification evidence ledger. Evidence: `crates/exec/src/remote/*`,
  `crates/exec/src/{shell_state,registry_output,session_cwd}.rs`,
  `crates/tools/tests/terminal.rs`, `crates/cli/tests/terminal.rs`. Gaps: real Modal/Daytona/
  Vercel SDK adapters and remote worker background detection, non-Unix PTYs, sudo askpass,
  auto shell_init consumption, per-task delegation shell-state chains, watcher descriptors/
  systemd scopes, verification-on-stop turn nudge, compression-lineage ownership
  (`docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`).

### TUI, RPC, MCP, vault/security and packaging

- **RPC/TUI depth** (#254/#269/#278/#286/#302/#314/#334/#341): server→client requests,
  prompt routing, branch/config/control methods, background subagent registry/live controls
  and RPC, hosted-room RPC/driver, TUI rich markdown/themes/session picker/search/clipboard/
  paste/editor/queue/subagent dock/todo panel/goal-loop bars/context gauge/approval paging/
  clarify locks/todo wire projection, dynamic slash catalog/completions/path completion.
  Evidence: `crates/rpc/tests/{method_coverage,server_requests,subagents,todo_projection,
  tui_completion_config}.rs`, `crates/tui/tests/{app_tests,loopback}.rs`,
  `docs/parity/TUI_RICH_DEPTH_PARITY.md`, `crates/rpc/GAPS.md`, `crates/tui/GAPS.md`.
  Gaps: 190 unported RPC methods (group list in `crates/rpc/GAPS.md`/`inventory.md`), TUI
  Ink/mouse/attachments/i18n/voice/skin/plugin-command execution/streamed reasoning snapshot
  gaps, per-session host cache, etc.
- **MCP interactive** (#248/#273/#292/#316/#329/#342/#351): interactive OAuth browser/device
  PKCE/DCR/callback/flow sessions/quarantine, sampling/elicitation incl. URL mode and remote
  transport, resources/prompts/utility tools, presets/catalog/install, lazy schema startup,
  supervisor/cooldown, host RPC seam and RPC lifecycle methods, dashboard OAuth callbacks,
  TUI host cards, gateway/CLI session integration. Evidence:
  `crates/tools/tests/{mcp_client,mcp_http,mcp_sessions,mcp_lazy,mcp_supervisor_depth,
  mcp_followups}.rs`, `crates/cli/tests/{mcp_oauth_cli,mcp_catalog_cli,mcp_probe_depth,
  mcp_sessions}.rs`, `crates/rpc/tests/mcp_lifecycle_rpc.rs`,
  `crates/gateway/src/api_server/dashboard/mcp_tests.rs`. Gaps: non-OAuth MCP dashboard CRUD,
  cross-profile connection adoption, in-flight cancellation/global push registry, subjective
  approval UI, subscription utility/caching, automatic URL-elicitation retry, CLI picker/git
  catalog installs, webhook delivery modes (`docs/parity/MCP_INTERACTIVE_PARITY_NOTES.md`).
- **Security, vault, secrets and redaction** (#252/#259/#273/#294/#326/#352): local ChaCha20
  vault (login/payment/address items/origins/TOTP/keychain seam/key migrate), external
  Bitwarden/1Password/command sources + resolver/CLI/doctor/dashboard, vault RPC methods and
  dashboard routes, scoped exact-value redaction registry, remaining redaction passes
  (control-split/ANSI, Webapp/Signal phones, Telegram escapes, Azure AccountKey/SAS,
  secret-reader/Helm, SendGrid/debug/CLI-flag/plugin patterns), file-read refusal/secret-file
  modes, security posture checks, permanent approval grants, plugin isolation audit. Evidence:
  `crates/config/src/vault/*`, `crates/config/src/secret_sources/*`,
  `crates/tools/src/redact/*`, `crates/cli/tests/{secrets_vault_cli,secret_sources_cli,
  security_cli}.rs`, `crates/rpc/tests/vault_rpc.rs`,
  `crates/gateway/src/api_server/dashboard/vault_tests.rs`. Gaps: Fernet file incompatibility,
  keychain profile clone/custody, interactive TTY wizards/PM installs/encrypted cache,
  plugin-provided sources, trusted CDP typing/payment confirmation, dashboard interactive
  unlock prompt cards, multiplex per-profile secret reconciliation, redaction edge regexes/
  mode distinctions (`docs/parity/SECRETS_VAULT_PARITY.md`, `SECURITY_REDACTION_PARITY.md`).
- **Packaging and operations** (#319/#325/#346): backup/restore depth (manifestless/ZIP64/
  symlinks/modes/cross-process lock/external memory state/live gateway reservation/OAuth grant
  merge/quick restore), uninstall cleanup (code checkout guards/OS wrappers/launchers/caches/
  service hooks), update hooks (pre-update snapshots/config migrate/relay migrate/service
  restart/state.db guard), verify + verification evidence ledger, gateway service management
  (systemd/launchd/Windows/s6 plans+apply+managed overlay+supervision) and OTLP HTTP JSON
  export/log wiring. Evidence: `crates/cli/tests/{backup_cli,uninstall_cli,update_cli,
  gateway_service_cli,verify_cli,security_cli}.rs`,
  `docs/parity/PACKAGING_OPERATIONS_PARITY.md`, `AGENT_OBSERVABILITY_PARITY.md`. Gaps:
  credential mirroring/auth sharing/hub skill installs, full `--keep-host` replace/undo point,
  Windows read-only/junction/UAC details, git/fleet release update/signatures, detect_project_
  facts/streaming verify, sequential OSV/venv scan, periodic OTLP export/vendor SDK details,
  installer/release/docs/evals/batch/trajectory compressor.

### Profile transfer, session import and CLI/agent depth

- **Profile and session migration** (#306/#333/#343): profile identity/migration state,
  export/import archives, clone channels/sync imports/skill+MCP seeding/model pinning/keep-
  skills, agent importers (OpenClaw, Claude Code, Codex CLI, Cursor, Grok Bot, OpenBot),
  migration state commands, session import multimodal flattening/sidecars/usage tables/
  Bedrock issuer stamps/atomic batch lineage. Evidence: `crates/cli/tests/{profile_*,
  migrate_*}.rs`, `crates/sqlite/tests/session_import.rs`,
  `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md`,
  `SESSION_IMPORT_MIGRATION_DEPTH_PARITY.md`. Gaps: credential mirroring/auth sharing,
  hub-skill async installs, dynamic plugin channel inventory, multiplexer hot-serving,
  structured multimodal replay, `session_admissions`/`worker_executions` import, OpenBot
  SQLite/routine/archival mappings, plugin import-agent/sync.
- **Memory, auxiliary, goals/reliability/reasoning** (#277/#279/#308/#313/#338/#339):
  external memory providers manager/tool/CLI/dashboard/profile hooks, runtime reliability
  ladders/context safety, reasoning display channel/thinking parity/provider betas, production
  auxiliary task client/retries/fallback chains, auxiliary goal judge/loop/heartbeat drivers
  and idle automation, background review hooks/lifecycle. Evidence:
  `crates/cli/tests/{memory_provider_cli,memory_dashboard,automation_drivers,reasoning_display,
  reasoning_gateway,background_review_followups}.rs`,
  `docs/parity/{MEMORY_PROVIDERS,AUX_GOAL_DRIVERS,AGENT_RELIABILITY,REASONING_DISPLAY,
  AGENT_OBSERVABILITY}_PARITY.md`. Gaps: provider code loading/PM/background prefetch/LLM
  query rewrite/pre-compress hook; auxiliary fast-model/quarantine/entitlement/parameter-strip/
  stream-recovery/full main fallback; gateway pollers/cross-process loops; reasoning rejected-
  signature persistence/Bedrock cachePoint/commentary/host gaps; legacy host reliability
  callers.
- **Tool/media/browser/kanban/auxiliary depth** (#247/#255/#258/#260/#276/#287/#289/#297/
  #305/#307/#312/#315/#331/#338): media/speech providers + codecs (image/video/vision/TTS/STT
  with loopback tests), browser CDP/browser-use/dialog/vault/cloud/launcher seams, computer-use
  cua-driver status/transport, kanban dispatcher/notifier/goal gate/artifacts/scratch
  workspace, auxiliary x_search/desktop_ui/project/catalog/connections/setup_beat, web
  depth/DNS pinning/timeouts/cancellation, document PDF/legacy Office extraction, execute_code
  sandbox/lifecycle/output depth, checkpoints/rollback/undo hints, process notifications/
  handoff/receipts/cwd writeback, goals coercion/deferral/tool validation, checkpoint manager.
  Evidence: tests under `crates/tools/tests/{media_tools,browser_computer_use,kanban_goal_gate,
  web,auxiliary_tools,document_toolchain,execute_code}.rs`, `crates/cli/tests/{browser_computer_
  use_cli,kanban_cli,checkpoints_*}.rs`, and linked `docs/parity/*.md`. Gaps: media managed
  gateways/local runtimes/transcode matrices, browser launcher/cloud/profile/CUA daemon,
  kanban production judge/worktree/supervision, desktop UI backend absent, auxiliary hosted
  connectors/catalog remote install, document bounded heuristics, execute_code remote SDK
  adapters, etc.
- **CLI interactive depth** (#290/#298/#327): interactive `hermes tools` UI/post-setup/
  restrictions, interactive setup terminal/tools/model/config migration prompts, status
  deep probes/platform connectivity, model/MoA/fallback pickers, `config migrate` required-key
  prompts. Evidence: `crates/cli/tests/{tools_cli,interactive_pickers,status_cli,config_cli}.rs`,
  docs/parity `TOOLS_CONFIG_UI_PARITY.md`, `INTERACTIVE_PICKERS_PARITY.md`,
  `STATUS_DEEP_PROBES_PARITY.md`. Gaps: MCP server:tool targets/full provider catalogs/
  curses UI/downloads, setup tts/gateway summary, Codex/Anthropic OAuth submenu/Portal
  partitioning/live custom `/v1/models`, status OAuth/platform detail/footer/parallel probes.

### Differential harness verification

Environment used: a temporary upstream Python 3.14 venv under the approved temp
directory, with upstream core dependencies from `pyproject.toml` (excluding
`browser-harness`/Pillow/pillow-heif/resvg-py/nemo-relay because of the Pillow
resolver conflict) plus `aiosqlite`, `pyyaml`, `anthropic` and `pytest`. The
Rust side was built from this branch with `cargo build --locked -p hermes-cli`
(`CARGO_INCREMENTAL=0`, shared workspace target directory). Each script ran with
an isolated `TMPDIR` and loopback/fixture modes only; the temp venv was removed
afterward.

**Pass (27/27):** all differential scripts passed at `403e2102`:
`compare_anthropic_messages.py`, `compare_approval_policy.py`,
`compare_approval_write_gate.py`, `compare_chat_completions.py`,
`compare_codex_responses.py`, `compare_codex_responses_stream.py`,
`compare_compaction.py`, `compare_compaction_native.py`, `compare_cron_due.py`,
`compare_cron_expression_due.py`, `compare_cron_list.py`,
`compare_cron_run_numeric.py`, `compare_gateway_chat.py`,
`compare_gateway_http.py`, `compare_mcp_list.py`, `compare_patch_file.py`,
`compare_patch_v4a.py`, `compare_profile_selection.py`, `compare_profile_show.py`,
`compare_read_file.py`, `compare_scripted_turn.py`, `compare_session_import.py`,
`compare_skills_list.py`, `compare_todo.py`, `compare_turn_budget.py`,
`compare_write_file.py`, and `provider_usage_differential.py`. The affected
optional modes also passed: Anthropic streamed/`--soul`/`--from-profile`,
Chat Completions streamed/`--fixture-tools`/`--soul`, buffered and streamed
Responses `--soul`/`--reasoning-effort` and the `order`/`thinking-only`
scenarios.

**Resolved (11/27; prior failures):**

| Script | Resolution |
| --- | --- |
| `compare_anthropic_messages.py` | Harness now compares the persisted runtime identity trailer (`Model`/`Platform`) after #213 and applies upstream's static-prefix cache split for persona sessions; Rust prompt unchanged. |
| `compare_chat_completions.py` | Harness expects the persisted runtime identity system message with and without SOUL; Rust prompt unchanged. |
| `compare_codex_responses.py` | Harness passes the runtime identity system prompt as instructions and replays captured `codex_message_items`; Rust captures every assistant message item like upstream `_OutputScan._message` and replays `output_text` content arrays and status. |
| `compare_codex_responses_stream.py` | Same message-item capture/replay and `codex_message_items` harness fix; streamed instructions are compared in both persona modes. |
| `compare_cron_list.py` | Rust normalizes missing/null `next_run_at` to `"?"`; harness projects the six parity fields from the extended `--json` records added in #190. |
| `compare_cron_run_numeric.py` | Restored pre-claim numeric cron occurrence validation against the expression/timezone lattice in `cron run`; added Rust regression tests. |
| `compare_gateway_chat.py` | Harness expects the profile system prompt with its runtime identity trailer and strips it when isolating request-level ephemeral system text; Rust behavior unchanged. |
| `compare_gateway_http.py` | Gateway compatibility `VERSION` now falls back to the pinned upstream base version `0.23.6` (`HERMES_VERSION` override preserved). |
| `compare_read_file.py` | Removed the extra generic Bearer pass so `Authorization` headers use upstream's single partial-mask pass (`DemoOp...7890`); egress residue sweep retained. |
| `compare_session_import.py` | Harness verifies real committed WAL snapshot frames import with unchanged source entries/bytes (matching #333's WAL support), while retaining `-journal` sidecar refusal coverage. |
| `compare_todo.py` | Harness compares the direct out-of-scope tool refusal to upstream `_invalid_tool_name_error_content` (matching Rust `invalid_tool_name_error`), not the bridge-only `unavailable_in_session_reason` text. |

**Limitations:** live credential/network/daemon and platform surfaces (Docker/SSH/
cloud, Telegram/Discord/Slack/email/SMS loopback servers with credentials, real
model providers, macOS Arm64 release build/CI) were not exercised here. The
upstream Python dependencies were installed into a temporary venv with exact
pyproject pins for the included packages; excluded optional packages were not
needed by these scripts. A fresh isolated release build and platform CI matrix
remain required before release.

### Ordered remaining gap list (concise)

The full ordered audit is in [inventory.md](inventory.md) "Remaining in-scope gaps". In
priority order: (1) resolve the 11 differential failures above and run full Linux/macOS/
Windows/Arm64 CI plus live-credential/daemon verification; (2) close remaining RPC/client
protocol gaps (190 upstream RPC methods, TUI/ACP gaps); (3) close dashboard router gaps
(227 upstream routes and SPA parity); (4) gateway/platform/hosted-room/outbound/webhook and
approval-authority gaps; (5) agent/provider/aux/native-adapter/reliability gaps; (6) tools/
MCP/plugins/skills/terminal/media/browser/CPU/kanban gaps; (7) operations/vault/security/
profile-migration gaps; (8) inventory generator extraction gaps.

## Reconciliation through `dev/port` at `e79e830` (#385)

Refreshed against upstream pinned `403e21026342e4fb5856fee10926213e10b9e678` after the
merged feature wave #353–#385. Detailed behavior, tests and bounded gaps live in the
linked `docs/parity/*` and crate parity notes; this section supersedes older gap lists.

- **CLI, config, pickers, status and release tooling**: auxiliary model menu/pricing/tools
  UI depth (#353/#384), custom endpoint + LM Studio probing and Anthropic auth submenu,
  full/deep status rows and sessions browse/filter (#384), release metadata/artifact
  verification/git-fleet update seams and gateway/backup edges (#372), legacy gateway
  service migration and `--messaging-off` backup switching (#372). Remaining picker/status/
  release gaps in `INTERACTIVE_PICKERS_PARITY.md`, `STATUS_DEEP_PROBES_PARITY.md`,
  `TOOLS_CONFIG_UI_PARITY.md`, `PACKAGING_OPERATIONS_PARITY.md`.
- **Dashboard and TUI**: theme/plugin/cron/git/profile routes (#354), admin routers (#363),
  remaining routers slices 2 and 3 covering pairing, skills hub, profiles, portal,
  connections, messaging, uploads, audio, transfer, webapp, gateway control, health
  retirement, ops import, downloads/media and profile/admin controls (#373/#383), TUI
  skin/statusbar/picker/slash/prompt seams (#359) and terminal/OSC 7501/IDE setup/runtime
  seams (#382). Remaining route/SPA/TUI gaps in `DASHBOARD_PARITY.md`,
  `DASHBOARD_REMAINING_ROUTERS_SLICE2_PARITY.md`,
  `DASHBOARD_REMAINING_ROUTERS_SLICE3_PARITY.md`, `TUI_RICH_DEPTH_PARITY.md`.
- **RPC, ACP and protocol**: extended session/spawn/compression/side-agent methods (#356),
  remaining slice 2 local stores/runtime seams (#371), slice 3 session/activity/tools/
  metrics/images/handoff methods (#376), and slice 4 learning/inbox/prompt admissions/pets/
  workers/producers — **294/294 contract-listed upstream RPC names implemented** (#385);
  ACP server/client terminal, elicitation, hooks, MCP pass-through (#369) and conversation
  controls/persistence/relay limits/projection (#381). Behavioral gaps remain in
  `crates/rpc/GAPS.md`, `RPC_REMAINING_SLICE{2,3,4}_PARITY.md`, `ACP_SERVER_PARITY.md`.
- **Gateway, platforms and delivery**: remaining platform adapters LINE/SimpleX/BlueBubbles/
  Buzz/Photon/Raft/A2A/MS Graph/WhatsApp bridge (#362), Discord/Slack interactive approvals
  and follow-ups (#355), durable approvals/coalescing/policy, hosted-room waiters/replicas/
  publication/service/peer HTTP, daemon queue drain, webhook admission/profile routing,
  outbound queue retention and bot-chain gates (#365); platform/messaging/outbound slice 2
  is active. Gaps in `PLATFORM_MESSAGING_PARITY_NOTES.md`, `PLATFORM_EXTENSIONS_GAPS.md`,
  `GATEWAY_APPROVAL_PARITY.md`, `WEBHOOK_EMAIL_SMS_PARITY_NOTES.md`.
- **Providers, auth, catalog and usage**: provider pool seeding/locks/leases/classifiers and
  native route/auth seams (#361), AWS STS config, Google metadata project lookup, Azure
  client-cert/azd sources, Qwen request policy, live catalog pagination/filtering, Portal/
  Nous and OpenCode Go usage gauges, Nous JWT agent-key and peer-rotation recovery (#378).
  Gaps in `NATIVE_PROVIDER_ADAPTERS_PARITY.md`, `MODEL_CATALOG_DEPTH_PARITY.md`,
  `MODEL_PRICING_USAGE_DEPTH_PARITY.md`, `PROVIDER_AUTH_COMPLETION_PARITY.md`.
- **Agent/runtime/tools/media**: compaction remainder strategies/estimates/hygiene/summary
  seams (#366), background review/memory provider seams (#358), differential parity fixes
  (#360, 27/27 passing), media/speech gateways and xAI video/desktop host/kanban judge/
  worktree/supervision (#364), browser launcher/cloud/real-profile/CUA daemon/vendor SDK/
  sudo askpass (#370), session search/web tools/execute-code interpreter (#374), MCP OAuth
  flow records/URL elicitation retry/terminated notices (#375), cron health/memory/OTLP/log
  sinks (#380), skills roots/readiness/scanner/curator/hub (#368), plugins PM/admission/
  object providers/in-process refusal/process groups (#367). Remaining gaps in the linked
  `docs/parity/*` and `crates/*/GAPS.md`.
- **Operations, security and migration**: vault login/OTP/checkout classification with
  stamped CDP fill verification, approval display/structured redaction, plugin capability/
  unload cleanup and dashboard audit/rate limiter/posture (#379); session import/profile
  transfer credential mirroring/OAuth stripping/cross-platform clone-remove/agent import
  metadata (#377). Remaining gaps in `SECRETS_VAULT_PARITY.md`,
  `SECURITY_REDACTION_PARITY.md`, `PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md`,
  `SESSION_IMPORT_MIGRATION_DEPTH_PARITY.md`.
- **Still open for release**: live/platform verification and macOS Arm64 release build/CI;
  live-credential/daemon/vendor SDK verification; remaining dashboard routes and SPA/TUI,
  messaging/outbound/webhook, provider/native/auth, tool/MCP/plugin/skills/terminal/media/
  browser/kanban, ops/vault/security/migration, release/evals/docs and inventory-generator
  gaps recorded in the per-feature parity docs and [inventory.md](inventory.md).
