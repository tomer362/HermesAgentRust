# Hermes Rust port checklist

Track the port against Nous Research Hermes Agent at
`403e21026342e4fb5856fee10926213e10b9e678`. Keep the
[parity ledger](parity.md) as the record of behavioral evidence. The
[upstream inventory](inventory.md) (data in `inventory/*.tsv`) lists every
upstream tool, command, route and key with its port status.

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
  - [x] Port the native `clarify` tool: schema, 1–5 question validation, choice and
    multi-select limits, the `(Recommended)` label, redacted display copy, answered/skipped/
    unanswered result JSON, and a plain-REPL stdin prompt with numbered choices, an `Other`
    free-text path and cancel-on-EOF. Gateway/TUI transports remain open.
  - [x] Port `session_search` discovery and browse: case-insensitive scan over stored message
    payloads, hidden-source exclusion, cron demotion, role filtering, newest/oldest ordering
    and marked snippets. Scroll/read/search-in-session shapes, FTS5 ranking, lineage projection
    and hydration bookends remain open.
  - [x] Gate external invocations on per-call approval and persist refusals
    without starting the tool.
  - [ ] Port approval prompts, policy configuration, and grants.
    - [x] Resolve bounded prompt outcomes and keep session grants in memory.
    - [x] Persist permanent grants per profile and expose listing and revocation.
    - [x] Load the core approval settings from the selected profile.
    - [x] Apply `HERMES_YOLO_MODE`, `approvals.mode: off`, and
      `approvals.single_query_mode` to workspace `write_file` and `patch`.
    - [ ] Wire CLI and gateway prompt transports.
      - [x] Add an interactive CLI prompt: `hermes chat` without `-q` runs a
        line-oriented session with the classic `once/session/always/deny`
        prompt, timeout, and persisted `always` grants.
      - [x] Port the classic-CLI slash commands the Rust port can back: `/help`,
        `/new` (`/reset`), `/clear`, `/history`, `/usage`, `/compress`
        (`/compact`), `/model` (show, `<name>`, `--provider` custom entries and the openrouter/anthropic built-ins with aliases, `--global` (rewrites stale base_url/api_mode), `model.persist_switch_by_default`, API-local switch note,, `--session`, `--once`, `reset`), `/approvals [mode]`
        (show and persist), `/status`, `/resume <exact-id>`, `/quit --delete`,
        plus the registry, prefix expansion and unknown-command hints.
      - [x] Port `/retry` and `/undo [N]` over a durable soft-delete session rewind
        (`SqliteSession::rewind_user_turns`; compaction-prefix turns are refused).
      - [ ] Port the remaining slash commands:
        `/model` `--reasoning`, `--refresh`, `--runtime`, built-in (non-custom) `--provider`
        names and the picker, `/status` egress line,
        expanded `/context all`, full `/save` metadata and force-mode redaction, picker/number resume selection, and
        `/compress here|focus|--preview`.
      - [x] Port `/yolo` (per-session approval bypass, locked by a profile `.env` or
        process `HERMES_YOLO_MODE`, cleared by `/new` and `/resume`) and `/memory`
        (`pending`, `approve`, `reject`, `approval <on|off>` over `memory.write_approval`
        and `<profile>/pending/memory`). Memory writes stage when `memory.write_approval` is on and replay on
        `/memory approve`. Open: persisting `/yolo` in session metadata, ANSI state colors.
      - [x] Report the native Rust package version and target with `/version` (`/v`).
      - [x] Resolve `/resume` targets by exact title or unique ID prefix.
      - [x] Port `/title`: show the active session ID and title, sanitize and
        queue titles before the first turn, save after its first message, and
        reject duplicate titles.
      - [x] Port `/new <title>` and `/reset <title>`: strip inline skip tokens,
        sanitize and queue valid titles for the new session, and start untitled
        with the upstream warning when a title is invalid or already used.
      - [x] Show a read-only estimated context breakdown in interactive chat.
      - [x] Export the current local transcript with `/save json|md|html` without overwriting files.
      - [ ] Port the TUI and multi-line input.
      - [x] Wire the gateway approval transport: streamed chat turns emit
        `approval.request` and take answers at `POST /v1/runs/{id}/approval`;
        buffered turns resolve from `approvals.unattended_mode`.
      - [x] Port `/v1/runs` create, status, events (SSE with replay) and stop,
        including `approval.responded`.
      - [x] Port the `/v1/runs` concurrency cap (`gateway.api_server.max_concurrent_runs`,
        429), `tool.completed` previews and error flags, prepare-versus-model
        error text, and `turn_exit_reason` / `runtime` fields.
      - [x] Port `/v1/runs/{id}/steer` (queued text delivered as a user message
        after the next tool batch, leftover text as `pending_steer` on the
        terminal event; also drained before each model call that follows a tool
        result, as upstream's pre-API-call drain) and the authority-less
        `clarify` and `resolve-unknown` refusals.
      - [x] Port the durable `/v1/runs` idempotency store: keys, fingerprints
        and run status persist in the profile's `sessions.sqlite3`
        (`hermes_sqlite::SqliteRunStore`, 24 hour retention of terminal rows),
        replay and status survive a restart, and a run whose gateway died
        reads `interrupted`.
      - [ ] Port the rest of `/v1/runs` (room-grant retention and
        `acknowledged_at`, durable events, session authority behind clarify and
        resolve-unknown, cap on chat and responses turns),
        `resolve_all`, and
        approvals on the Responses and session-chat surfaces.
    - [ ] Decide whether ordinary workspace writes should stay fail-closed.
      Upstream gates only `~/.ssh/config` and shell startup files, which Rust
      already hard-denies by path.
    - [x] Apply cron and unattended-platform modes and import upstream
      permanent allowlist entries. Explicit `cron run` resolves approvals from
      `approvals.cron_mode`; `approvals import-allowlist` imports
      `command_allowlist`.
    - [x] Consult imported grants at approval time: the `terminal` tool matches
      `command_allowlist` entries (exact text or glob, gated by the compound-command check) and grants by pattern key and legacy alias.
  - [x] Enforce selected toolset scope before approval and replay blocked
    calls as ordinary tool results.
  - [x] Port `hermes tools list|enable|disable --platform` and the bare/`--summary` report:
    registry-backed validation, the port's default CLI toolsets, comment-preserving
    `platform_toolsets.<platform>` writes, and per-platform summaries.
  - [ ] Port the interactive `hermes tools` configuration UI, provider post-setup hooks and
    upstream platform-scoped toolset restrictions.
  - [ ] Port path and backend execution scope and remaining toolsets.
    - [x] Extract command execution into `hermes-exec`: the `ExecBackend` contract (run with
      timeout, background spawn, signal, stdin, cwd mapping, cleanup), a backend registry keyed
      by `terminal.backend` (local implemented; upstream-known but unported names fail explicitly
      and unknown names use upstream's `Unknown environment type`), bounded output capture, and
      the background process registry moved out of `hermes-tools`. Docker, SSH, Modal, Daytona
      and Vercel Sandbox backends, requirement checks, PTYs, persistent shell snapshots and
      surfacing the unavailable reason remain open.
    - [x] Port the `web` toolset (`web_search`, `web_extract`) on upstream's default
      Firecrawl backend (`FIRECRAWL_API_KEY` / `FIRECRAWL_API_URL`): schemas, SSRF and
      secret-URL gates, char budget with head+tail truncation, base64 image placeholders,
      binary-page detection, redaction, `--toolset web` and gateway `platform_toolsets`.
      Also Tavily, Perplexity, Exa, Parallel, Keenable, SearXNG and Brave (free) with
      `web.backend` / `web.search_backend` / `web.extract_backend` selection and autodetect.
      Also the `web_search` memo (in-memory, single-flighted, limits bucketed to 10/20/50/100)
      and the `web_extract` disk cache under `cache/web` (`web.cache_enabled`,
      `web.cache_ttl_minutes`, `web.cache_exempt_hosts`; cached final URLs re-run the website
      blocklist and private-URL gates on every hit).
      DDGS, xAI, OpenAI-native, the Nous gateway, keyless tiers and `web.provider_tier` remain open.
    - [x] Port the `security.website_blocklist` policy for `web_extract` (config domains and
      shared files, `*.` globs, parent-domain match, fail-open on bad config, `blocked_by_policy`
      on refused entries and on blocklisted redirect targets). Open: the other URL-capable tools
      (vision, browser, skills hub).
    - [x] Port `security.allow_private_urls` (with legacy `browser.allow_private_urls`, env
      `HERMES_ALLOW_PRIVATE_URLS` incl. explicit-false precedence) and `security.fake_ip_ranges`
      (undeclarable-range validation) for the web SSRF gate; defaults stay restrictive and the
      metadata floor is never lifted. Open: managed-scope pin, netmask-style CIDR entries.
    - [x] Port the foreground `terminal` tool on the local backend: schema, workspace
      cwd scope, timeout with process-group kill, truncation and redaction, dangerous
      command detection (subset), approval flow, and unknown-effect recovery.
    - [x] Port terminal `background=true`, over-cap timeout promotion and the
      `process_manage` tool (list/poll/log/wait/kill, stdin errors) on the local backend
      with output caps, process-group kill on kill and on session end. Notifications,
      watch patterns, heartbeat, `persist_on_release`, handoff and restart
      persistence are recorded gaps.
    - [x] Gateway-lifetime background process registry shared across requests, ids
      scoped per session (foreign ids answer `not_found`), killed on SIGINT/SIGTERM
      shutdown. The `processes.json` restart-recovery checkpoint is a recorded gap.
    - [ ] Terminal gaps: PTY and stdin for background processes, non-local
      backends, persistent shell state, the full detection tables, spill files, and
      default `hermes-api-server` exposure (see the parity ledger).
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
    - [x] Port V4A multi-file patches (`patch` argument): Add, Update, Delete, and Move,
      validated in full before any write.
    - [x] Port the similarity fuzzy patch strategies (`block_anchor`, `context_aware`;
      `indentation_flexible` and `trimmed_boundary` are subsumed by `line_trimmed`).
    - [x] Port the Unicode-whitespace hard-wrap subset of `whitespace_collapsed`.
    - [x] Port read_file `N|` gutter recovery for targeted and V4A patches (strip, whole-line rule
      for a single numbered line, `new_string` gutter refusal, stripped note, miss suffix).
    - [x] Port patch match diagnostics: `Did you mean` hints on no-match, the `Found N matches`
      listing of matching lines in ambiguity errors, and the similarity-strategy boundary
      `note`, for both the targeted patch and V4A.
    - [x] Port the stale-edit `_warning` for targeted and V4A `patch` (mtime drift since
      the last read or write, partial-read notice; never-read files stay silent).
    - [x] Port V4A deleting files above the read limit (no content needed, `# Deleted:` diff)
      and the per-file `lint` result field for added and updated files.
    - [x] Run the real linters (`node`, `npx tsc`, `go vet`, `rustfmt`, Python parse) when
      present, with the lint-delta text, and add `lint` to `write_file` and single-file `patch`.
    - [ ] `lsp_diagnostics` and the LSP-dependent lint tiers (LSP skip, trusted-workspace
      skip, managed Node).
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
  - [x] Port `hermes config path`, `env-path`, `get`, `set`, `unset`, `show`, `edit` and `check`
    over the selected profile: the bundled upstream `DEFAULT_CONFIG` merge, escaped-dot and
    greedy literal key navigation, comment-preserving nested block edits, scalar and
    structured-literal coercion, list/mapping shape guards, credential masking (`--raw` opt-out),
    credential-shaped `.env` routing, bare `model` redirection and `--force` section replacement.
  - [x] Port `hermes config migrate` schema filling: add missing `DEFAULT_CONFIG` keys with their
    defaults, preserve comments, stamp `_config_version`, report missing optional environment
    variables, and refuse a file written by a newer build.
  - [ ] Port the remaining config gaps: per-version migrations and retired-key removal, managed-scope
    pins, secret references, `${VAR}` expansion, check diagnostics, the live-gateway notification,
    terminal env bridges, scalar-as-one-item list slots, and exact `config show` rendering.
  - [x] Read the `terminal` section's timeout, cwd, home_mode, lifetime_seconds,
    process_wait_auto_notify, client_env_passthrough and docker_mount_cwd_to_workspace;
    `terminal.timeout` drives the default command timeout, while the backend-dependent values
    await Docker/SSH/Modal and the wait-notification behavior.
  - [x] Port `hermes dump` setup summaries: version/OS/profile/home, model and provider, effective
    terminal backend, API-key presence with optional redacted prefixes, toolsets, MCP servers,
    memory provider, platforms, cron and skill counts, and user config overrides.
  - [ ] Port dump's git provenance and plugin versions/sources.
  - [x] Port `hermes completion bash|zsh|fish`: walk the live clap parser and print the
    upstream-style script, including top-level commands, subcommands and flags, and
    profile-name completion after `-p`/`--profile` and for profile actions that take a name.
    The profile directory is the upstream `~/.hermes/profiles` default; the selected Rust
    state directory is an open gap.
  - [x] Port `hermes backup --quick`: timestamped state snapshots under `state-snapshots/`
    with config.yaml, .env, sessions.sqlite3 and cron/jobs.json, a size manifest, atomic
    staging, label collisions and pruning beyond the quick retention limit. The full zip
    backup and snapshot restore remain open.
  - [x] Port `hermes status`: the one-screen summary (model, provider, authenticated providers,
    gateway, platforms, jobs) and the environment, terminal, API-key, platform, cron and session
    sections; `--full`/`--deep` print every ported section. The Nous tool gateway, platform
    connection probes and deep connectivity probes remain open.
  - [x] Port `hermes logs`: list profile log files with sizes and ages; tail the last N lines
    (chunked reads for files over 1 MiB) with level, session, `--since` and component filters,
    carrying the verdict of unstamped continuation lines; live `--follow`. Chat and cron turns
    append `agent.log` with size rotation; the gateway.log writer (gateway feature) and the
    root-home update/handoff logs (read from the selected profile) remain open.
  - [x] Port the diagnostics commands: `doctor` (`--fix`, `--ack`, `--live` probes, model/provider/
    auxiliary credential validation, advisories, OAuth rows, linger), `debug share|delete` (public
    summary upload, `--nous`, pending sweep), `gateway status|start|restart|stop`, `monitoring
    status`, `prompt-size --platform`, and `sessions refresh-prompts` with persistent epochs
    (evidence in `parity.md` "Diagnostics commands").
  - [ ] Diagnostics gaps: OTLP exporter for gateway monitoring, browser live probe, s6/Windows
    supervision checks and `gateway install/uninstall/setup` (service management).
  - [x] Resolve credentials and env through the selected profile `.env` (python-dotenv syntax, `.env` beats process env, launch-only keys, profile isolation, no process-env mutation) for all three provider adapters, Firecrawl, the gateway API settings and yolo mode.
  - [ ] Credential gaps: `${VAR}` interpolation, project `.env`, `.op.env`/external secret sources, managed `.env`, credentials in `config.yaml`, remaining raw env reads (terminal timeout, proxies, skills platform).
  - [x] Preserve session parent IDs and timestamps in atomic imports.
  - [x] Preserve Python session source labels during atomic imports.
  - [x] Preserve Python session title, model, end reason, and token counters during atomic imports.
  - [x] Preserve Python message timestamps, token counts, finish reasons, and reasoning fields during atomic imports.
  - [x] Preserve Python session cost, billing, cwd/git, origin/chat identifier columns and derived message/tool-call counts during atomic imports.
  - [x] Maintain `message_count`/`tool_call_count` atomically on every appended message (new and imported sessions), as upstream `_bump_session_counters` does.
  - [x] List bounded Rust profile sessions read-only, ordered by last activity, with default automated/empty filtering and `--all` / `--source` overrides.
  - [x] Report `hermes sessions stats`: total sessions (excluding archived rows when the flags exist), total stored messages, per-source session counts and database size, without loading content or creating the database.
  - [x] Map imported `reasoning`, `reasoning_content`, `reasoning_details` and `codex_reasoning_items` into replayed assistant messages per adapter (Chat Completions carriers and must-echo pad, Anthropic thinking blocks with per-route signature policy, Responses encrypted items).
  - [x] Import validated Python session model configuration as metadata.
  - [ ] Import multimodal content, sidecar-backed snapshots, `anthropic_content_blocks`/`codex_message_items` sidecars, Bedrock issuer stamps, and the remaining session columns (activity and compression state); migrate profile and configuration state.
  - [x] Preserve Python archive, auto-archive and pin flags as profile-local import metadata.
- [ ] **Model providers and routing.** Inventory every bundled provider and
  port authentication, adapters, streaming, mixed text and tools, retry and
  fallback, limits, usage, and error behavior. Compare request and event traces.
  - [x] Register the chat-completions-compatible provider plugins (deepseek, fireworks, nvidia,
    huggingface, ollama-cloud, alibaba/alibaba-cn, zai, minimax/minimax-cn, xiaomi, novita,
    deepinfra, gmi, stepfun, upstage, arcee, nebius-token-factory, ai-gateway, nous, qwen-oauth,
    kilocode, opencode-zen/go and xai) with upstream names, aliases, endpoints, credential
    variables and base-URL overrides, and verify host-inferred wire modes (xAI Responses,
    MiniMax Messages).
  - [ ] Finish provider plugin data and quirks: model catalogs and default auxiliary models,
    DeepSeek thinking extras, LM Studio reasoning options, TokenHub effort, Vertex/Bedrock/Azure
    adapters, OAuth and credential-pool providers, model picker and capability tables.
  - [x] Port credential pools (`crates/providers/src/pool.rs`): `auth.json` `credential_pool.<key>`
    entries, `credential_pool_strategies` (fill_first, round_robin, random, least_used), request
    counts, upstream exhaustion TTLs and reset times, dead entries and the 24 h prune, and rotation on
    401/402/429 inside every main model client (CLI, interactive `/model`, cron, gateway) with a
    one-shot refresh on an OAuth 401. Port `hermes auth add|list|remove|reset|refresh` and the Nous
    Portal device-code login and refresh-token grant (`crates/providers/src/oauth.rs`). Open:
    seeding pools from env vars and singleton logins, the cross-process pool lock, leases and
    `max_concurrent`, per-model cooldowns, error-body reasons and classifier verdicts (billing),
    `auth priority|status|logout|disconnect|upgrade`, the shared Nous store and `providers.nous`
    singleton, the Nous inference URL as the route endpoint, JWT labels, OAuth for other providers
    (Codex, Anthropic, xAI, Qwen, MiniMax), pools for auxiliary and background-review clients, and a
    masked key prompt.
  - [x] Send buffered Anthropic Messages requests and replay parallel tools.
  - [x] Persist and replay assistant text that accompanies a tool batch.
  - [x] Receive Anthropic text and fragmented tool arguments over SSE.
  - [x] Scope ambient Anthropic API keys to the official HTTPS API host and
    use an explicit Hermes key for custom endpoints.
  - [x] Add buffered generic OpenAI Responses requests, assistant text before function calls, and function-output replay.
  - [x] Stream generic OpenAI Responses text and replay completed function calls after a successful terminal event.
  - [x] Capture, persist, and replay encrypted Responses reasoning items (buffered and streamed) and request `include: ["reasoning.encrypted_content"]`.
  - [x] Send the generic Responses `reasoning: {effort, summary}` field and conditional `include` from `agent.reasoning_effort` (none/false disable, per-route effort clamping), retry reasoning-only turns with upstream's nudges, and replay reasoning that follows a function call by output index.
  - [x] Type non-completed Responses terminals (buffered and streamed) like upstream `_normalize_codex_response`: `incomplete` with `content_filter` is a provider block, other `incomplete` reasons (`max_output_tokens`) are truncation, `failed`/`cancelled` carry only the status (provider error body is never echoed); all fail the turn without dispatching calls, except: `max_output_tokens` truncation with visible text and no function call is continued up to 3 times (partials replayed as assistant messages, nudge from the second), and `content_filter` returns upstream's safety-filter reply (generic provider label). Open: reasoning-only truncation retry with reasoning off and a boosted output cap, keeping the partial on continuation exhaustion, and dropping the refused turn from history.
  - [x] Recover chat-completions and Anthropic output-cap truncation like upstream `turn_truncation.py` (shared `model/truncation.rs`): `finish_reason=length` / `stop_reason=max_tokens|model_context_window_exceeded` text turns are continued (fragment as assistant row plus the output-limit nudge, up to the 4-truncation ceiling, which keeps the stitched partial or the no-visible-text copy), reasoning-tag-only truncation ends the turn with the thinking-exhausted copy, a truncated tool call is retried up to 4 times with upstream's boosted `max_tokens` (never executed; refusal copy afterwards), and `content_filter`/`guardrail_intervened`/Anthropic `refusal` (with `stop_details`) return the safety-filter reply. Repetition guard ported separately (next item). Open: prompt-filled-window notice, Ollama/GLM suspicious-stop rewrite, content-filter fallback chain, reasoning-off retry (these adapters send no reasoning config), dropping the refused turn from history, and `max_completion_tokens` routing for the boost.
  - [x] Port upstream `agent/repetition_guard.py` (`model/repetition.rs`): `is_repetition_dominated` (line echo, 60-char window count, periodic run; 400-char minimum), `is_runaway_repetition` (also at most half distinct lines) and `RunawayStreamWatch`. A length-truncated text fragment that is repetition-dominated ends the turn with the `Response Stopped - Repetition Detected` copy before any continuation; a completed (`stop`/`end_turn`) buffered reply of 16,000+ chars that is runaway is discarded with the same copy; the chat-completions stream is cut mid-loop once the watch trips (checks from 16,000 chars, tail window 64,000). Upstream has no repeated-identical-tool-call guard in `agent/`, so none is added. The Anthropic text stream and the chat-completions `reasoning_content`/`reasoning` channel are watched too (a runaway cuts the stream with the same copy), and the completed-reply stop path also covers Responses (`runaway_stop_copy`). Upstream has no Responses stream watch and no repetition abort on the Codex incomplete continuation (only the stop path applies there), so none is added. The Anthropic thinking channel is watched too (see the thinking item below). Open: chat `reasoning_details` (ignored), stop-path check on streamed text (only buffered replies are joined), the interrupt-checkpoint `REPETITION_LOOP_INTERRUPTED` replacement (no interrupt checkpoints yet), `failure_reason`/`failure_retryable` result stamping (no turn-result fields exist).
  - [ ] Port Codex OAuth, endpoint routing quirks, issuer stamping and cross-model drop, compaction items, message-item id replay, cache controls, profile-declared effort vocabularies, `reasoning.context`, xAI and profile-reasoning routes, the `invalid_encrypted_content` retry ladder, and full request policy.
  - [x] Place Anthropic Messages `cache_control` breakpoints (system and last three, or the tool-cache layout on `api.anthropic.com`), honour `prompt_caching.cache_ttl` (`auto`/`5m`/`1h`/off) and the route policy.
  - [x] Clamp Anthropic Messages cache TTL via route overrides inferred from the endpoint.
  - [x] Share upstream's empty / thinking-only response ladder (`agent/turn_empty_response.py::recover_empty_response`) across chat-completions, Anthropic and Responses (`model/truncation.rs::EmptyLadder`): a completed turn with no visible text and no tool call (reasoning-only via `reasoning_content`/`reasoning`, Anthropic `thinking` blocks, or an inline `<think>` block, or an empty reply) is retried with a request-only suffix on the tail user/tool message, never stored: one tool-results nudge when the tail is a tool message (not for inline thinking), then up to two thinking-only completion reminders. Previously chat-completions sent empty-content replies on and Anthropic failed thinking-only `end_turn`. Open: budgeted empty-response retries with jittered backoff and the deterministic-empty guard, fallback provider on exhaustion, housekeeping-tool reuse of prior content, machinery-turn quiet exit and the `(empty)` sentinel (exhaustion still ends as the existing `model returned an empty response` error), truly empty replies after the ladder are not retried.
  - [x] Port Anthropic extended thinking (`model/anthropic/thinking.rs`, `reasoning_replay.rs`): `_thinking_kwargs` from `agent.reasoning_effort` (adaptive `thinking`+`display: summarized`+`output_config.effort` for Claude 4.6+/unknown Claude/Kimi with xhigh to max on the 4.6 family; manual `budget_tokens` plus `temperature: 1` and `max_tokens >= budget + 4096` for legacy Claude and compat models such as MiniMax; none for Haiku through 4.5; `disabled`/`between_tools`/omitted off per family; nothing when no effort is configured), the `interleaved-thinking` beta header when thinking is on, buffered and streamed `thinking`/`redacted_thinking` parsing with `signature_delta`, sanitised blocks stored as `reasoning_details` (plus joined `reasoning`) and the ordered `anthropic_content_blocks` sidecar for signed thinking interleaved with `tool_use` (replayed in stored order, tool inputs re-sourced from the calls), replay through the existing per-route `_manage_thinking_signatures`, and a `RunawayStreamWatch` on thinking deltas (a runaway cuts the stream with the repetition copy). `with_reasoning` is wired in `providers.rs`, `cron_run.rs`, `gateway.rs` (`gateway_thinking`) and `/model` switches (`ChatModel::set_name`). Open: reasoning display (no reasoning turn event exists; needs a `show_reasoning` config key, a reasoning channel on `TextOutput` for all three adapters and CLI rendering, so not done with the nudge port), the other `_COMMON_BETAS` and the Bedrock/OAuth betas, `thinking_timeout_guidance`, rejected-signature recovery, Bedrock-minted reasoning filtering, summary calls carry no thinking.
  - [x] Resolve profile `agent.reasoning_overrides` against the selected model for Responses requests.
  - [ ] Port the adaptive `auto` 1h upgrade, provider-name TTL overrides and routes, custom-provider `prompt_caching` capabilities, static system prefix splits, and the cache warmer.
  - [x] Infer supported native API modes from the selected provider URL.
  - [x] Emit normalized token usage for completed buffered provider replies.
  - [x] Emit normalized token usage for successful provider streams.
  - [x] Include normalized cache-read and cache-write counters in usage events.
  - [x] Report the 1-hour cache tier and reasoning tokens, price each call from a
    bundled official-docs subset, and accumulate durable per-session usage.
  - [x] Port `session_model_usage` (per-model breakdown split on mid-session
    model switches), gateway durable accounting through the CLI per-call path, and
    compaction-summary (`compression` task) auxiliary usage.
  - [ ] Port the remaining pricing routes (live catalogs, Bedrock, Fireworks,
    MiniMax, fast and served service tiers), actual cost, auxiliary usage for
    other tasks, and a one-time seed of `session_model_usage` for older sessions.
- [ ] **Agent behavior.** Port prompts, context assembly and compaction, memory,
  budgets, delegation, and recovery. Compare replay, ordering, and persisted
  results at public entry points.
  - [x] Send the selected profile’s SOUL.md in Chat Completions CLI turns.
  - [x] Send the selected profile’s SOUL.md in Anthropic Messages and Responses CLI turns.
  - [x] Port the built-in `memory` tool (add, patch, remove, batch `operations`) over the
    profile's `memories/MEMORY.md` and `USER.md`, with char limits, duplicate and
    threat scanning, and the frozen prompt snapshot after SOUL.md on all three adapters.
  - [x] Port `hermes memory status|off|reset`: built-in MEMORY.md/USER.md enablement and
    memory-tool availability, clearing `memory.provider` through comment-preserving config
    edits, and erasing the built-in stores with target selection, sizes and a confirmation gate.
    External provider setup and plugin status remain open.
  - [ ] Finish built-in memory: external memory providers (NFKC folding in the threat
    scan is ported). (Write-approval staging, `/memory` commands, the background-review delete gate
    and memory nudges are ported; see the background review item below.)
  - [x] Port the post-turn background review (`agent/background_review.py`) for interactive chat:
    `memory.nudge_interval` user turns / `skills.creation_nudge_interval` tool iterations
    (default 10 each, 0 disables), `auxiliary.background_review.{enabled,provider,model,base_url,
    api_key,key_env,api_mode}` (upstream default on; a route needs provider and model, then the
    reviewer replays a 24-message digest), upstream's memory, skill and combined review prompts,
    a detached reviewer restricted to `memory`/`skill_manage`/`skills_list`/`skill_view`, origin
    `background_review` on staged records (`[auto]` in `/memory` and `/skills pending`), the
    unattended memory patch/remove gate (always staged), skill delete refusal and
    read-before-write, background skill writes always scanned and re-scanned on approve, and the
    `Self-improvement review:` summary. Also ported: the API gateway (chat completions, streamed and
    buffered, and `/v1/runs`) reviews after a committed turn with one reviewer per session; a review
    that comes due while one runs is dropped, as upstream does;
    `/model` (and a gateway turn on a changed profile) moves the reviewer's main route; the fork's
    calls are recorded on the parent session under task `background_review`; and the fork's
    dispatch whitelist admits `read_file`/`search_files` when the parent has the file toolset.
    One-shot runs and cron do not review (upstream skips both). Outbound delivery of the summary
    stays disabled (stderr only). Open: reading skill files through `read_file` does not count for
    the read-before-write guard (the workspace cannot reach profile state),
    `auxiliary.background_review.{max_input_tokens,extra_tools,reasoning_effort}`, the managed
    local idle deferral queue and preempted-review requeue (no managed llama-server here), the curator ownership/pin/lock delete
    guards (deletes are refused outright), `/refine`, `display.memory_notifications`.
  - [x] Persist each session's assembled system prompt, reuse it on resume across the
    CLI, gateway (chat completions, runs) and cron, and import it from Python snapshots.
  - [ ] Port upstream's system-prompt rebuild conditions beyond a missing prompt (runtime
    identity lines, refresh epochs, compression rebuilds) and tool-array pinning.
  - [x] Configure the chat model-call budget through the selected profile or CLI.
  - [x] Compact long Chat Completions history: the `compression.*` trigger, the
    protected head and token-budget tail with intact tool pairs, the upstream
    summary request, and a durable replacement history that resumes without
    removing stored rows.
  - [x] Project eligible old generic tool results before the compaction window is chosen.
  - [x] Sample oversized compaction input with bounded prior summaries and ordered tool results.
  - [x] Ground the historical task snapshot in the latest redacted user turn being compacted.
  - [x] Add exact issue and pull request identifiers to the lean compaction anchor index.
  - [x] Insert the deterministic fallback summary when the summary request fails, abort on
    terminal failures, and persist the summary-failure cooldown and anti-thrash strikes per session.
  - [x] Port the remaining lean anchor categories (commits, branches, files, errors, handles, URLs)
    with upstream ordering, caps, noise filter and budget cut-off.
  - [x] Summarize old results of the terminal, read_file, search_files, write_file, patch, memory,
    todo_list and process_manage tools with the upstream per-tool stubs, refused-call and `FAILED`
    outcomes (including generic tools), and rebuild and persist the session system prompt at the
    compaction commit boundary.
  - [x] Read skill-scaffold user turns (`/skill`, bundle, auto-load) as typed in the anchor index,
    task snapshot, focus hint and fallback summary.
  - [ ] Finish context compaction: stubs for tools the port lacks (browser, web, delegate, execute_code,
    skill, vision, clarify, cronjob), duplicate-result back-references, image stripping and archive
    pointers.
  - [x] Classify summary failures by typed class and HTTP status carried from the provider adapters,
    retry once on the main model after a distinct `auxiliary.compression.model` fails, back off after a
    structural no-op, skip the summary call after two fallbacks in a row or a feasibility strike, and
    record usage for summary calls that fail after a response.
  - [x] Route `auxiliary.compression` to its own endpoint: non-`auto` named providers (`openai`, `anthropic`, `openrouter`, or any with a `base_url`), a distinct `base_url` and `api_key`/`key_env`, `api_mode` or URL-inferred api mode, and usage billed under the auxiliary model and endpoint, keeping the main-model retry.
  - [x] Named custom providers (`providers:` dict and legacy `custom_providers:` list) as the main model route (`model.provider`, CLI chat, gateway, cron) and as `auxiliary.compression.provider`: alias matching, `base_url`/`url`/`api`, `api_key`, `key_env`, `api_mode`/`transport`, default model, `extra_headers`, `enabled: false`, and upstream's key order and `no-key-required` placeholder.
  - [ ] Port the rest of the auxiliary provider registry (OAuth and pool providers, `key_cmd`, custom `extra_body`/TLS/`session_affinity_header`, `inherit_from` plugin tasks), and other auxiliary tasks.
  - [x] Send compaction summary requests through the Anthropic Messages and
    Responses adapters (upstream request body per api_mode, tool history as
    text on Messages) and compact gateway turns with the profile's
    `compression.*` settings.
- [ ] **Gateway, scheduling, and protocols.** Port session ownership, messaging
  adapters, gateway APIs, stdio and WebSocket JSON-RPC, ACP, cron, and PTY
  transport. Verify auth, framing, delivery, duplicate suppression, and restart.
  - [x] Port the durable delivery-obligation ledger store (`SqliteDeliveryLedger`):
    pending → attempting → delivered/failed/abandoned rows, the attempt cap, retry times,
    interrupted-row recovery and stale/terminal pruning. Owner-pid liveness, coordination
    claims, redelivery markers and backoff timers remain open; the router now records each
    attempt through `deliver_with`.
  - [x] Port the transport-independent delivery chunker in `hermes-gateway` (`chunking`)
    (`gateway/platforms/base_chunking.py` and its helpers): fence close/reopen with the
    language tag, retreat out of inline code spans and open Markdown links, move a table
    that fits to the next chunk or split between rows with header repetition, keep fenced
    pipes as code, `(1/3)` indicators, and UTF-16 measurement for Telegram. Also the
    `split_text_fence_aware` paragraph-atom and newline-preferred modes, `greedy_pack_blocks`,
    fence balancing and streaming-fence merging.
  - [x] Cron job management (create/edit/remove/pause/resume/run/cancel/incidents/notepad) with the upstream jobs lock; see parity.md "Cron job management". Open: delivery targets (incident `alerted`), skills/script/no-agent/monitor job execution, agent.log lines.
  - [x] List cron jobs from the selected profile without activating scheduling.
  - [x] Expand standard named schedules such as `@daily` into five-field cron expressions.
  - [x] Propose missing next-run recovery for normalized one-shot and interval jobs.
  - [x] Calculate uncached recurring cron grace for supported cadence cases.
  - [x] Recognize three-letter month and weekday names in supported cron expressions.
  - [x] Verify the stored occurrence of a supported numeric cron job before an explicit prompt-only run.
  - [x] Add persistent, explicitly released per-job claim groundwork; scheduler integration and Python recovery parity remain open.
  - [x] Add an explicit, opt-in `hermes cron tick` single pass: stale-claim recovery, grace and missed-run handling, durable claims, prompt-only execution, `jobs.json` outcome and advancement. No loop, daemon, delivery, or skills/scripts/toolsets; the Python ledger, quota/unreachable ladders remain open.
  - [x] Apply profile `cron.catch_up_missed` in an explicit tick, with per-job overrides and grace limits.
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
  - [x] Port gateway implicit session IDs derived from the conversation fingerprint.
  - [x] Port server-side tool execution for gateway chat turns, with the
    profile model-call budget and `hermes.tool.progress` SSE events.
  - [x] Port gateway chat idempotency keys and `X-Hermes-Session-Key`.
  - [x] Port the inbound messaging router (`crates/gateway/src/router.rs`): upstream session keys,
    allowlist/pairing authorization, unauthorized-DM `pair`/`ignore`/`decline`, a persisted
    key → session route with `/new` and `/reset`, one turn per session with `busy_input_mode`
    interrupt (default) or queue and the debounced busy acknowledgement, and chunked replies.
    Interrupted tool batches are closed before the next turn (`settle_interrupted_tools`).
    Open: steer into a running turn, other gateway slash commands, idle/daily session resets,
    upstream's `sessions.json`, approval prompts on messaging platforms, reply/media context,
    home-channel owner notices, bot loop guard and `*_ALLOW_BOTS`, the durable admission FIFO.
  - [x] Port the Telegram platform core (`crates/gateway/src/telegram.rs`) and serve it from
    `hermes gateway` beside the API server: `getMe`, `deleteWebhook`, `getUpdates` long polling with
    backoff, text and caption messages (dm, group, forum topics, channel posts), plain-text
    `sendMessage` replies in 4096-unit UTF-16 chunks with reply parameters and topic thread, one inline
    429 retry, typing. Open: MarkdownV2/rich formatting, media, edits and streaming drafts, reactions,
    keyboards and approval buttons, `require_mention` and addressing, albums, webhook mode, proxies and
    fallback IPs, the polling stall watchdog, DM topic lanes, home channels.
  - [x] Port the DM pairing store and `hermes pairing list|approve|revoke|clear-pending`
    (upstream files and limits). Open: the cross-process file lock, legacy `pairing/` migration,
    allowlist mirroring on approve/revoke, WhatsApp alias matching.
- [ ] **Plugins, skills, and integrations.** Port bundled tools and plugins,
  media, execution backends, MCP, skills, and discovery catalogs. Verify
  permission and lifecycle behavior and the opt-in external Python bridge.
  - [x] List bounded profile-local skill metadata through the native CLI.
  - [x] Inspect installed profile-local skill metadata and preview without executing it.
    Upstream registry inspection remains open.
  - [x] Offer `skills_list` and `skill_view` (`--toolset skills`, gateway default) with
    progressive disclosure, linked files under the skill directory, enablement filtering and the
    persisted `## Skills` prompt index. Open: plugin skills, external/project skill roots, readiness env capture and preprocessing, the
    per-session catalog cache, and the hermes-agent help guidance.
  - [x] Offer `skill_manage` (create, targeted and full-rewrite patch, write_file, remove_file,
    delete; atomic batches with rollback; no-follow path and symlink protection; size and
    frontmatter validation; `skills.write_approval` staging; opt-in scan; `SKILLS_GUIDANCE`).
    Open: curator ownership/pin/lock guards, usage and audit ledgers, `skills.create_dir` and
    external roots, the skill linter and `skills_guard` scanner.
  - [x] Review staged skill writes in the interactive CLI: `/skills pending|approve|reject|diff|approval`
    (aliases apply, deny, drop, mode; `all` targets). Approval replays through the validated,
    symlink-safe `skill_manage` path. The gateway answers the same review for a buffered chat message
    `/skills ...` (gate-off notice, unknown-subcommand reply, 3000-char diff truncation).
    `/skills approval on|off` (CLI and gateway) persists `skills.write_approval` (verified after
    write) and gates the running session live. The gateway answers `/memory ...` the same way (shared memory review; `approval on|off` persisted and read back; upstream has no gate-off notice or diff there). Open: `hermes skills` hub subcommands (upstream has no pending CLI subcommands).
  - [x] Offer the profile's `platform_toolsets.cli` (default todo, clarify, memory, skills) in interactive `chat`
    when no `--toolset` flag is given. Open: file, terminal and web stay behind explicit flags.
  - [x] Filter the local catalog by source and profile skill enablement.
  - [x] List configured MCP servers from the selected profile without contacting them.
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

## Misc CLI follow-ups

- Model catalog and picker: the Rust port has no per-provider model lists or live `/v1/models` catalog, so upstream's `hermes model` picker (`subcommands/model.py`, `main.py:select_provider_and_model`, Nous login flags), `moa configure` (`moa_cmd.py:_cmd_configure`, `_pick_slot`) and `fallback add` (`fallback_cmd.py:cmd_fallback_add`) are open; `hermes model` stays a partial non-interactive summary.
- `skills opt-out --remove` / `opt-in --sync` (`skills_hub.py:do_opt_out`, `do_opt_in`) need the bundled-skill manifest and sync (`tools/skills_sync_bundled_ops.py`), which the port lacks.
- `plugins`: install, update, update-all, search, browse, doctor, check-updates, adopt, trust-update-url, pack install (`plugins_cmd_install.py`, `plugins_cmd_update.py`, `plugins_cmd_catalog.py`, `plugin_packs.py`) and a line-by-line audit of the ported subcommands; planned as a separate feature.

## Completion

The port is complete when every in-scope upstream capability has a ledger
entry with merged Rust implementation and verification evidence for its public
behavior. Track external services by their exposed contracts. Record any
required live validation as open until verified. Compare release builds for
startup, first streamed response, large-session resume, peak memory, and gateway
throughput. Verify that all accepted PRs are present on `dev/port`.

## Profiles: non-Unix gaps
- `profile create --clone/--clone-all` drops symlinks on non-Unix (upstream `copytree(symlinks=True)`, profiles.py:1155-1195, also re-creates NTFS junctions); `crates/config/src/profile_clone.rs:copy_tree`.
- `profile_remove::force_kill` is a no-op off Unix; `gateway_pid::terminate` already uses `taskkill /T /F` there, so the SIGTERM-then-SIGKILL escalation (profiles.py:1597-1610) collapses to one forced kill.

- [ ] Approvals, hooks, webhook and MCP config commands: `approvals suggest|test`, `hooks list|test|revoke|doctor`, `webhook subscribe|list|remove|test` and `mcp add|remove` are ported with upstream output (see the parity ledger). Open: MCP connection probe, tool discovery/selection, OAuth and presets (`hermes_cli/mcp_config.py:710-747`, needs an MCP client); the unported `redact_sensitive_text` passes listed in `redact/text.rs` and the parity ledger (YAML/spaced-config/Python-repr/credential-store assignments, PGP/PuTTY keys, strict URL and form-body passes, `file_read`/`code_file` modes); heredoc/eval handling in the `approvals.deny` projections (`approval/detection/deny_projection.py:32`); upstream's parser-budget scan-incomplete verdict (`approval/detection/patterns.py:414`) and the full sudo-stdin command-position walk (`approval/detection/sudo_stdin.py`).
