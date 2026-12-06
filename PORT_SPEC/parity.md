# Parity ledger

Track implementation order and merges in [the port checklist](TODO.md).
Status begins at planned. Use implemented for locally verified Rust behavior and
verified for merged behavior with parity evidence. Split each group into
individual feature rows as its contracts are inventoried. Attach the exact
upstream revision, fixture or test invocation, compared outputs, and merged PR
for every verified row.

| Capability | Upstream reference | Acceptance evidence | Status |
| --- | --- | --- | --- |
| CLI turn, streaming, tool result, resume | `run_agent.py`, `agent/conversation_loop.py`, `hermes_cli/main.py` | Differential comparison below, CLI event and failure tests, local contention test | Verified for the scripted slice in [PR #1](https://github.com/tomer362/HermesAgentRust/pull/1) |
| Session identity | `session_rules/session_ids.py` | Upstream interactive ID recognizer, exact spelling on SQLite round-trip, collision refusal, lock path isolation | Verified for the fixture CLI in [PR #2](https://github.com/tomer362/HermesAgentRust/pull/2) |
| Named profile selection and state isolation | `hermes_cli/main.py`, `hermes_cli/profiles.py` | Five differential selection cases, separate SQLite histories, linked-state denial | Fixture CLI evidence in [PR #3](https://github.com/tomer362/HermesAgentRust/pull/3) |
| Config, profiles, authentication, import, session lifecycle | `hermes_cli/`, `hermes_state.py`, `persistence/` | Precedence, profile isolation, ID preservation, rollback, restart | Verified one-session text import |
| OpenAI-compatible text turns | `agent/chat_completion_nonstream.py`, `agent/turn_response_intake.py` | Loopback HTTP request and resume compared to Python | Scoped adapter |
| Responses encrypted reasoning replay | `agent/codex_responses_adapter.py` (`_capture_encrypted_item`, `_replay_reasoning_items`, `_preflight_encrypted`) and `agent/transports/codex.py` (`_reasoning_fields` include) at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::buffered_responses_replays_encrypted_reasoning_across_resume`, `provider::streamed_responses_replays_encrypted_reasoning_across_resume`; `tests/compare_codex_responses.py` and `compare_codex_responses_stream.py` compare replayed input and `include` across a resumed session | Implemented; generic route only, no issuer stamps, compaction items, or message-item ids |
| Responses reasoning controls | `agent/transports/codex.py` (`_resolve_reasoning`, `_reasoning_fields`), `agent/reasoning_effort.py` (`clamp_effort`, `codex_supported_efforts`), `hermes_constants.py` (`parse_reasoning_effort`, `resolve_reasoning_config`), `agent/turn_empty_response.py` (thinking-only retry hint) and `agent/codex_responses_adapter.py` (`_ReplayItem` ordering) at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::responses_reasoning_fields_follow_profile_effort`, `provider::{buffered,streamed}_responses_keeps_reasoning_only_turns`, `provider::responses_reasoning_only_turns_fail_after_nudges_are_exhausted`, `provider::{buffered,streamed}_responses_replays_reasoning_after_call_by_output_index`; `tests/compare_codex_responses.py` (`--reasoning-effort`, `--scenario order`, `--scenario thinking-only`) and `compare_codex_responses_stream.py --reasoning-effort` | Generic route only; profile-declared vocabularies remain open, along with `reasoning.context`, xAI/profile-reasoning routes, or Codex backend |
| Buffered generic Responses turns | `agent/transports/codex.py`, `agent/codex_responses_adapter.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::codex_responses_preserves_preamble_and_replays_function_output`; `tests/compare_codex_responses.py` compares input conversion, tool schemas, normalization, and replay against the pinned transport | Implemented in scratch; buffered generic route only; failed, cancelled and other incomplete terminals are typed errors (`provider::responses_classifies_incomplete_and_failed_terminals`); `max_output_tokens` truncation with visible text and no function call continues up to 3 times, replaying each partial as an assistant message and adding the nudge from the second continuation (`provider::{buffered,streamed}_responses_continues_after_max_output_tokens`, `provider::responses_stops_continuing_after_three_attempts`), and content_filter returns the safety-filter reply with a generic provider label (`provider::responses_content_filter_returns_a_policy_reply`); gaps: reasoning-only truncation does not retry with reasoning off and a boosted cap, exhaustion errors instead of keeping the partial, and the refused turn is not dropped from history |
| Streamed generic Responses turns | `agent/transports/codex.py`, `agent/codex_runtime.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::streamed_codex_responses_*`; `tests/compare_codex_responses_stream.py` compares streamed input, terminal assembly, calls, and text with the pinned transport/assembler | Implemented in scratch; generic SSE slice |
| Context compaction (trigger, window, summary request, replacement history) | `agent/context_compressor.py` (`_compute_threshold_tokens`, `_find_tail_cut_by_tokens`, `_scan_window_handoffs`, `_build_summary_prompt`, `_summary_placement`, `_sanitize_tool_pairs`), `agent/model_metadata.py` (`estimate_messages_tokens_rough`), `agent/context_compressor_typed_input.py`, `hermes_cli/config_defaults.py` (`compression.*`) at `403e21026342e4fb5856fee10926213e10b9e678` | `crates/runtime/tests/compaction.rs`, `crates/cli/tests/compaction.rs`; `tests/compare_compaction_native.py` compares the Anthropic and Responses summary bodies with `build_anthropic_kwargs` and `_CodexCompletionsAdapter._build_responses_kwargs` over every compacting scenario; `crates/cli/tests/compaction.rs` and `gateway_compaction.rs` loopback tests; `tests/compare_compaction.py` runs the pinned `ContextCompressor` (lean mode) and `hermes compaction plan` over 16 transcripts and compares threshold, tail budget, token estimate, should-compress, window bounds, kept messages with summary placement, and the exact summarizer request (incl. iterative update) | Implemented for the default lean strategy on Chat Completions, Anthropic Messages and Responses (CLI and gateway turns); `legacy` tail mode, pre-summary pruning for tools the port lacks, duplicate-result back-references and archive pointers, input sampling above 160K chars, post-summary snapshot/anchor/recovery sections, timeouts for hygiene passes, micro and native compaction, images, system-prompt and tool-schema overhead in the estimate, the rest of the `auxiliary.compression` provider registry (`openai`, `anthropic`, `openrouter` and any `base_url` route with `api_key`, `key_env` and `api_mode` are ported through `crates/cli/src/auxiliary.rs`; keys and `OPENAI_BASE_URL` resolve through the profile `.env` then the process environment; an unknown provider keeps summaries on the main model), streamed Responses summaries, `prompt_cache_key`, and Responses reasoning controls on the summary call are open |
| Providers, routing, context, memory, delegation | `agent/`, `providers/`, `plugins/` | Request and event replay, retry limits, cancellation, context and budget boundaries | Planned |
| Tools, approvals, execution backends | `tools/`, `approval/`, `terminal_backends/` | Catalog and result contracts, admission, capability scope, process cleanup | Planned |
| Gateway, adapters, service APIs, ACP, scheduling | `gateway/`, `tui_gateway/`, `acp_adapter/`, `cron/` | Identity, auth, framing, replay, duplicate delivery, job claims, restart | Planned |
| Plugins, skills, MCP, and catalogs | `plugins/`, `plugin-catalog/`, `skills/`, `optional-mcps/` | Discovery and install, lifecycle, permissions, inventory, compatibility worker | Planned |
| TUI, dashboard, desktop, and accessibility | `ui-tui/`, `web/`, `apps/` | Interaction flows, keyboard and terminal handling, shared session state | Planned |
| Packaging, releases, documentation and evals | `scripts/`, `docker/`, `nix/`, `website/`, `evals/` | Target install, upgrade, repair, rollback, distributions and benchmark evidence | Planned |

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
  (optionally `--session`) switches the model name for the rest of the session
  and prints `Model switched`; `--global`, `--once`, `--provider`, `--reasoning`,
  `reset`, the picker, the provider line, the next-turn self-identification note
  and the session-row model update remain open.
- `/approvals` prints `Approval mode: <mode> (persistent profile setting).`;
  `/approvals manual|smart|off` persists `approvals.mode` in the profile
  `config.yaml` (in-place text edit that keeps comments; flow and block mappings;
  an unsupported shape reports `Failed to save approval mode`) and re-reads the
  effective mode; other values print the usage line. Managed-scope policy is open.
- `/status` prints the `Hermes CLI Status` block: session ID, path, title, model
  (provider shown as `unknown`), approvals, created, last activity (the REPL
  start time; no stored activity stamp), lifetime tokens and `Agent Running: No`.
  The reasoning, context-usage and yolo-bypass lines and the egress section are open.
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
  is still present. Gaps: no background-review `[auto]` origin; batch pins are computed
  against the pre-batch entries only.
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
pinned `patch_tool`. Rust also verifies diff redaction. The current scope
uses literal matching. Lint results and non-UTF-8 files remain open;
V4A patches are covered in "V4A multi-file patches" below.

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
- Open: `lsp_diagnostics` and the LSP-dependent lint tiers (LSP-redundancy skip,
  untrusted-workspace skip, Hermes-managed Node); Python is checked by an external
  interpreter rather than in process, so a host without Python reports the skip text.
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
following it. Programmatic directory output, extraction, full content redaction,
missing-file suggestions, read deduplication, large files, and remote backends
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

Ripgrep ignore rules, exact modification-time ordering, multi-root arguments,
permission diagnostics, and repeated-search tracking remain open.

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
filtering and count-only results. Multiline patterns, full ignore
rules, and upstream zero-match guidance remain open.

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
and count searches over a PGP block. Inline text on delimiter lines is
redacted with the rest of the line. PuTTY, age, and base64-encoded PEM formats
remain open.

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

Implicit session ID derivation, tool execution, `/v1/responses`, runs and sessions, profile multiplexing, and
managed service lifecycle remain open.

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
durable and never writes them. `_build_response_conversation_history` governs
the Responses store, which is a separate route and is not ported here.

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
keeps the same semantics in `crates/cli/src/gateway/idempotency.rs`:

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
config, archive/pin flags, activity and compression state remain open.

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
opt-in, `anthropic_content_blocks` and `codex_message_items` sidecars, Bedrock
and Vertex/Azure platform endpoints, Gemini and profile-declared carriers,
Bedrock issuer stamps, rejected-signature suppression, and `reasoning_details`
string sanitization.

## Read-only cron listing

`hermes cron list` reads the selected profile’s cron store. The pinned
comparison verifies effective pause state, labels, and disabled-job filtering
with `--all`. Rust also supports JSON output and refuses linked cron paths.
Scheduling, execution history, delivery, and write commands remain open.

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
scoping is unchanged. `profile show` still never opens `.env`. Open gaps: `${VAR}` interpolation,
project-directory `.env`, `.op.env`, external secret sources, managed `.env`, and credentials
stored in `config.yaml`.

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
path is normalized as Python does. Open: the curator and background-review guards (locks, pinned
sidecar writes, read-before-write, archive-on-delete, `absorbed_into` consolidation rules), the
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
record. Record ids must be plain file names. Deviations: `approval on|off` only prints the
`hermes config set skills.write_approval` command (upstream's no-setter fallback); other `/skills`
subcommands answer `not supported by this port yet`; the gateway `/skills` review, `/memory`
review and the `[auto]` background-review origin are not ported; upstream has no `hermes skills`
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

Interop with `cron run`: the explicit run accepts every field the tick writes
(`last_dispatch`, `last_error`, `last_failure`, any `failure_streak`, `last_status`
of `ok`, `error` or `missed`, `grace_minutes`, `repeat` with a positive `times` not yet
reached). A `completed` job (retired one-shot or exhausted repeat) is refused with
"job is completed"; a one-shot with `last_run_at` is refused as already run.

Open: Python ledger rows (`missed xN`, executions, incidents), `cron.catch_up_missed`
config, dispatch-hold and outage grace extension, timezone-migration repair,
unreachable-model and quota retry ladders, `manual_run_at`/extra fires, claim
heartbeats, completed one-shot retention sweep, cron cadence cache, scripts, skills,
toolsets, delivery, and cross-process locking of `jobs.json` against Python.
Tests: `crates/cli/tests/cron_tick.rs`, `crates/sqlite/tests/cron_claims.rs`; no
Python differential test applies to this tick.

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
specialized, failed and refused cases. Results of tools the port does not have
(browser, web, delegate, execute_code, skills, vision, clarify, cronjob),
duplicate-result back-references, archive pointers and multimodal payloads
remain open. `crates/runtime/src/compaction/summarize.rs` unit tests cover each
summarizer.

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

Open gaps: write-approval gating and staged writes, the background-review delete
gate, NFKC folding in the threat scan (no normalization crate), external memory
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
target re-checked), `HERMES_ALLOW_PRIVATE_URLS` lifting everything but the
metadata floor, `HTTP <code> from origin[: reason]` for origin errors, the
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

Open gaps: DDGS, xAI, OpenAI-native and the Nous Tool Gateway / managed
Perplexity; the keyless tiers (Tavily/Exa/Parallel/Keenable without a key
report the missing-key error) and `web.provider_tier`; Exa and Parallel are
spoken to over REST rather than their SDKs, so SDK-specific error wording
differs (`<Vendor> <kind> failed: HTTP <code>: <body>`); config values for credentials (the selected profile `.env` and process environment are read); the
`security.website_blocklist` policy and `security.allow_private_urls` /
`fake_ip_ranges` config; the keyless rescue ring and keyless Firecrawl cloud;
search memo, bucketed limits, and the extract disk cache; storing the full text
of truncated pages (the footer uses upstream's "could not be stored" variant
because `read_file` cannot reach `cache/web`); `web.extract_char_limit` and
`web.extract_timeout` config; HTTP `Interrupted` cancellation; the `search`
subset toolset; `WEB_TOOLS_DEBUG` logs; DNS pinning at connect time (the
backend, not Rust, fetches pages, so rebinding applies to Firecrawl).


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
