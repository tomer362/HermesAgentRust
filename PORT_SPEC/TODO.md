# Hermes Rust port checklist

Track the port against Nous Research Hermes Agent at
`403e21026342e4fb5856fee10926213e10b9e678`. Keep the
[parity ledger](parity.md) as the record of behavioral evidence.

## Workflow

- Start each feature branch from the latest `dev/port`. Implement the first
  unblocked task in dependency order. Split a task into smaller feature PRs
  when its contracts can be validated independently.
- On each PR, record the upstream source, exercised behavior, tests, and
  compatibility gaps. Run formatting, Clippy, workspace tests, targeted
  Python differential checks where applicable, and the platform CI matrix.
  Keep first-party Rust free of unsafe code.
- Merge each validated feature branch back into `dev/port`. Verify the merge,
  update the checklist and ledger, then start the next feature from the new
  `dev/port` tip. Routine PRs do not require a separate designer review.
- Record blockers alongside the affected item and continue independent work.
  Mark an item complete only after its tested scope has merged.

## Merged foundation

- [x] Scripted turn loop, SQLite session lease, transcript, and resume (#1).
- [x] Interactive session IDs with exact spelling preserved (#2).
- [x] Named profile selection and separate session storage (#3).
- [x] Buffered OpenAI-compatible text turns and resume (#4).
- [x] OpenAI-compatible streamed text (#5).
- [x] Buffered and streamed call and result replay with fixture echo (#6).

## Remaining work in dependency order

- [ ] **Turn durability and recovery.** Verify cancellation, restart, and
  retry without repeating external effects.
  - [x] Save user input before calling the model and retry unanswered input
    without appending it twice.
  - [x] Persist fixture tool intent and each result at the upstream boundaries.
  - [x] Retry interrupted fixture batches while retaining completed results.
  - [x] Recover interrupted external invocations with an unknown-effect result
    and continue the batch without replaying the started call.
  - [ ] Verify effect reconciliation for production tools that can inspect or
    deduplicate operations in their backends.
- [ ] **Production tool dispatch.** Port schemas, toolsets, capability checks,
  approval flows, and execution lifecycles. Validate denied actions, filesystem
  and profile scope, timeouts, and child cleanup.
  - [x] Drive provider tool definitions and dispatch from the selected toolsets.
  - [x] Port the native `todo_list` tool and restore its snapshot on resume.
  - [x] Gate external invocations on per-call approval and persist refusals
    without starting the tool.
  - [ ] Port approval prompts, policy configuration, and grants.
    - [x] Resolve bounded prompt outcomes and keep session grants in memory.
    - [x] Persist permanent grants per profile and expose listing and revocation.
    - [x] Load the core approval settings from the selected profile.
    - [x] Apply `HERMES_YOLO_MODE`, `approvals.mode: off`, and
      `approvals.single_query_mode` to workspace `write_file` and `patch`.
    - [ ] Wire CLI and gateway prompt transports.
      - [ ] Add an interactive CLI prompt once `hermes chat` can run without
        `-q`; the Rust CLI has no terminal session to prompt today.
      - [ ] Wire the gateway approval transport.
    - [ ] Decide whether ordinary workspace writes should stay fail-closed.
      Upstream gates only `~/.ssh/config` and shell startup files, which Rust
      already hard-denies by path.
    - [ ] Apply cron and unattended-platform modes and import upstream
      permanent allowlist entries.
  - [x] Enforce selected toolset scope before approval and replay blocked
    calls as ordinary tool results.
  - [ ] Port path and backend execution scope and remaining toolsets.
    - [x] Add workspace-scoped `read_file` for UTF-8 text pagination.
    - [x] List workspace directories through `read_file`.
    - [x] Find workspace names by glob through `search_files`.
    - [x] Find files with matching lines and count matches through regex search.
    - [x] Mask credentials on raw HTTP header lines returned by `read_file`.
    - [x] Mask common contiguous provider keys in `read_file` output.
    - [x] Return redacted matching lines from single-line regex searches.
    - [x] Protect PEM and PGP private-key blocks across reads and searches.
    - [x] Return surrounding lines for workspace regex matches.
    - [x] Create new workspace text files through the approval and effect checkpoint.
    - [x] Create missing workspace parent directories after approval.
    - [x] Reject invalid JSON, YAML, and TOML before workspace writes.
    - [x] Refuse workspace writes containing read-file display text.
    - [x] Permit an approved overwrite after a complete fresh read or own write.
    - [x] Block overwrites after partial or redacted reads or an external edit.
    - [x] Preserve an existing UTF-8 BOM and CRLF line endings on overwrite.
    - [x] Deduplicate identical workspace read pages and stop unchanged-read loops.
    - [x] Report merge conflicts and large-file guidance on workspace reads.
    - [x] Apply approved literal targeted patches with snapshot checks and a diff.
    - [x] Add the pinned `line_trimmed` fallback for workspace patches.
    - [x] Match horizontal whitespace runs and retain replacement indentation.
    - [x] Match escaped control characters and refuse ambiguous line-break replacements.
    - [x] Report a verified already-applied patch without writing.
    - [x] Match hard-wrapped anchors in the supported ASCII-whitespace subset.
    - [x] Match Unicode-normalized anchors (`unicode_normalized`) while preserving file typography.
    - [ ] Port remaining fuzzy patch strategies (`block_anchor`, `context_aware`; `indentation_flexible`
      and `trimmed_boundary` are subsumed by `line_trimmed`), the Unicode-whitespace hard-wrap
      subset, and multi-file V4A edits.
    - [ ] Port document reads, redaction and read tracking, writes,
      search, and backend-specific file behavior.
- [ ] **Profiles, configuration, and migration.** Port config precedence,
  credential resolution, profile lifecycle, and snapshot import into a separate
  Rust store. Verify preserved IDs and relationships, rollback, stale state,
  and cutover with cron and outbound delivery initially inactive.
  - [x] Resolve the CLI model and endpoint from selected-profile settings and explicit flags.
  - [x] Import one text-only Python SQLite session into the selected Rust profile, preserving its exact ID and message order/content atomically.
  - [x] Import completed Python tool-call batches and resume without replay.
  - [x] Require a standalone snapshot, read it through an immutable SQLite URI, and verify source directory entries and bytes stay unchanged.
  - [x] Import multiple selected Python sessions in one destination transaction.
  - [x] Show profile path, configured model, and file presence without exposing credentials.
  - [x] Preserve session parent IDs and timestamps in atomic imports.
  - [x] Preserve Python session source labels during atomic imports.
  - [ ] Import multimodal content, sidecar-backed snapshots, and session metadata; migrate profile and configuration state.
- [ ] **Model providers and routing.** Inventory every bundled provider and
  port authentication, adapters, streaming, mixed text and tools, retry and
  fallback, limits, usage, and error behavior. Compare request and event traces.
  - [x] Send buffered Anthropic Messages requests and replay parallel tools.
  - [x] Persist and replay assistant text that accompanies a tool batch.
  - [x] Receive Anthropic text and fragmented tool arguments over SSE.
  - [x] Scope ambient Anthropic API keys to the official HTTPS API host and
    use an explicit Hermes key for custom endpoints.
  - [x] Add buffered generic OpenAI Responses requests, assistant text before function calls, and function-output replay.
  - [x] Stream generic OpenAI Responses text and replay completed function calls after a successful terminal event.
  - [ ] Port Codex OAuth, endpoint routing quirks, reasoning and encrypted-item replay, cache and reasoning controls, and full request policy.
  - [x] Infer supported native API modes from the selected provider URL.
  - [x] Emit normalized token usage for completed buffered provider replies.
  - [x] Emit normalized token usage for successful provider streams.
  - [x] Include normalized cache-read and cache-write counters in usage events.
  - [ ] Report cache tiers, pricing, and durable usage accounting.
- [ ] **Agent behavior.** Port prompts, context assembly and compaction, memory,
  budgets, delegation, and recovery. Compare replay, ordering, and persisted
  results at public entry points.
  - [x] Send the selected profile’s SOUL.md in Chat Completions CLI turns.
  - [x] Send the selected profile’s SOUL.md in Anthropic Messages and Responses CLI turns.
  - [x] Configure the chat model-call budget through the selected profile or CLI.
- [ ] **Gateway, scheduling, and protocols.** Port session ownership, messaging
  adapters, gateway APIs, stdio and WebSocket JSON-RPC, ACP, cron, and PTY
  transport. Verify auth, framing, delivery, duplicate suppression, and restart.
  - [x] List cron jobs from the selected profile without activating scheduling.
  - [x] Serve native gateway health routes and authenticated model listing.
  - [x] Serve authenticated, buffered chat completions for a plain-text user turn.
  - [x] Continue stored conversations through the authenticated session ID header.
  - [x] Stream authenticated gateway text replies from Chat Completions providers.
  - [x] Report prompt, completion, and total usage in gateway chat responses.
  - [x] Stream authenticated gateway text replies from Anthropic Messages and Responses providers.
  - [x] Apply the selected profile persona to authenticated gateway text turns.
  - [x] Cover fresh gateway request history ordering and failure semantics.
  - [x] Port gateway multi-message requests: system messages, client history,
    and validation errors.
  - [ ] Port gateway tool calls and implicit session IDs.
- [ ] **Plugins, skills, and integrations.** Port bundled tools and plugins,
  media, execution backends, MCP, skills, and discovery catalogs. Verify
  permission and lifecycle behavior and the opt-in external Python bridge.
  - [x] List bounded profile-local skill metadata through the native CLI.
  - [x] Filter the local catalog by source and profile skill enablement.
- [ ] **Client rewrites.** Port the TUI, dashboard, and desktop shell using the
  agreed Rust stack. Verify shared sessions, input, accessibility, terminal
  behavior, and recovery through normal entry points.
- [ ] **Packaging and operations.** Port supported install, update, repair,
  service, and uninstall flows for Linux, macOS, Windows, WSL2, and Android/Termux
  where applicable. Port release tooling, documentation, and evals.
- [ ] **Release verification.** Reconcile the inventory against the pinned
  upstream tree. Close all in-scope gaps and run end-to-end, upgrade, migration,
  rollback, safety, and performance checks on applicable targets.
  - [ ] Verify macOS Arm64 release builds and tests. PR CI uses the hosted
    macOS Intel runner after the Arm64 runner timed out waiting for capacity.

## Completion

The port is complete when every in-scope upstream capability has a ledger
entry with merged Rust implementation and verification evidence for its public
behavior. Track external services by their exposed contracts. Record any
required live validation as open until verified. Compare release builds for
startup, first streamed response, large-session resume, peak memory, and gateway
throughput. Verify that all accepted PRs are present on `dev/port`.
