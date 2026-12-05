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
| Buffered generic Responses turns | `agent/transports/codex.py`, `agent/codex_responses_adapter.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::codex_responses_preserves_preamble_and_replays_function_output`; `tests/compare_codex_responses.py` compares input conversion, tool schemas, normalization, and replay against the pinned transport | Implemented in scratch; buffered generic route only |
| Streamed generic Responses turns | `agent/transports/codex.py`, `agent/codex_runtime.py` at `403e21026342e4fb5856fee10926213e10b9e678` | `provider::streamed_codex_responses_*`; `tests/compare_codex_responses_stream.py` compares streamed input, terminal assembly, calls, and text with the pinned transport/assembler | Implemented in scratch; generic SSE slice |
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
`tests/approval/test_permanent_allowlist_reconcile.py`. CLI and gateway prompt
transports, production external tools, and tool-specific scope rules remain open.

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
its own refusal. `hermes chat` has no interactive mode, so there is no terminal
prompt to port, and cron, unattended-platform, gateway prompt transports and
`command_allowlist` import remain open.

```sh
cargo test --locked -p hermes-cli --test write_approval
cargo build --locked -p hermes-cli
/path/to/hermes-upstream/.venv/bin/python tests/compare_approval_write_gate.py \
  --upstream /path/to/hermes-upstream --rust-binary target/debug/hermes
```

The fifteen differential cases compare approve versus refuse against the actual
gate for each case.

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
spans always fail safely. Other fuzzy strategies remain open. It shares write approval, path protections,
structured syntax validation, and atomic replacement. A patch can begin
without a model read, and carries forward overwrite authority only if
the model already knew the complete file. Patch diffs apply workspace
redaction to both sides and are capped at 100,000 bytes.

`tests/compare_patch_file.py` checks ambiguous and successful literal and
line-trimmed matches,
write baselines, invalid JSON, missing files, and output bytes against
pinned `patch_tool`. Rust also verifies diff redaction. The current scope
uses literal matching. Fuzzy recovery, already-applied guidance, lint results,
non-UTF-8 files, and multi-file V4A operations remain open.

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
header the gateway starts a new session and sends the client history to the
model for that turn. Only the current user message and the assistant reply are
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
shape. Tool calls and tool role messages, implicit fingerprinted session IDs,
idempotency keys, `X-Hermes-Session-Key`, per-request model routing and the
`hermes_notification_category` field remain open.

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
at `u64::MAX`. Cache tiers, provider-specific billing adjustments, pricing,
and persistent accounting remain open. The script exercises buffered and
streamed replies.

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

Remaining difference: Python derives the session ID from the conversation
fingerprint, so a retry resumes the same session; Rust generates a random ID
per fresh request (implicit session IDs remain open), so a retry opens a new
session and the failed one stays as an unanswered orphan.

## Imported session lineage

Single and batch Python snapshot imports store parent session IDs and start
and end timestamps in the same transaction as messages. Imports also preserve
the Python session source label. Older schemas can omit these columns. The pinned session-import comparison covers exact IDs,
lineage, timestamp preservation, and rollback. Other metadata remains open.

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
installation and invocation remain open.

Authenticated gateway chat uses the same profile persona reader in all three
provider modes. The pinned gateway comparison verifies that unauthorized
requests do not read the persona, request fields cannot override it, and the
persona stays out of stored history.

## Hard-wrapped patch anchors

The hard-wrap fallback collapses ASCII whitespace runs and maps the result
back to original byte spans. It refuses the fallback when unsupported Python
whitespace appears, preventing a Unicode occurrence from hiding ambiguity.
The pinned comparison checks original layout, rival anchors, and unchanged
bytes after refusal. Unicode normalization and other fuzzy strategies remain open.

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
ported separately. `block_anchor`, `context_aware`, upstream's quote/backslash
escape-drift checks for non-exact strategies, and the Unicode-whitespace
hard-wrap subset remain open.
