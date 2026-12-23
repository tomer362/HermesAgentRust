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
  - [x] Port `session_search`: FTS5-ranked discovery with adaptive/full hydration and bookends,
    hidden-source exclusion, cron demotion, role/date/exclude filters, scroll, read,
    lineage-scoped search-in-session, browse and sidecar refusal
    (`crates/tools/src/session_search.rs`, `crates/sqlite/src/session_search.rs`). Tests cover
    all five shapes, snapshots, compaction-lineage visibility and redaction differences.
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
      - [x] Port the remaining slash commands (#214):
        `/model` `--reasoning`, `--refresh`, `--runtime`, built-in `--provider` names and
        picker, `/status` egress line, expanded `/context all`, full `/save` metadata and
        `redact`, numbered resume picker, and `/compress here|focus|--preview`
        (`crates/cli/src/{interactive,context_cmd,egress,manual_compress,save_transcript}.rs`;
        `cli/tests/slash_remainder.rs`).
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
      - [x] Port the bounded TUI and multi-line input (`crates/tui`, #229): streaming/tool
        transcript, multi-line composer/editing/history, session picker/resume/new/status/stop,
        slash palette, server-request prompt cards and reconnect/replay recovery
        (`tui/tests/{app_tests,loopback}.rs`). Remaining upstream UI gaps are in
        `crates/tui/GAPS.md`; the classic line REPL remains single-line.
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
      - [x] Port durable `/v1/runs` enhancements: durable run event log/replay after restart,
        retention horizons (`acknowledged_at`, room-grant horizon), `resolve_all` approval alias,
        shared concurrency cap across runs/chat completions/Responses, room-grant run scoping and
        streamed approval answers (`sqlite/src/run_idempotency.rs`,
        `gateway/src/api_server/{runs,approval}.rs`; `gateway_runs.rs`,
        `gateway_responses.rs`). Open: session authority behind clarify/resolve-unknown still
        answers the upstream authority-less refusal (`409 not_found`) and full parity for
        chat/Responses surfaces has the caveats in `DASHBOARD_PARITY.md`.
    - [ ] Decide whether ordinary workspace writes should stay fail-closed.
      Upstream gates only `~/.ssh/config` and shell startup files, which Rust
      already hard-denies by path.
    - [x] Apply cron and unattended-platform modes and import upstream
      permanent allowlist entries. Explicit `cron run` resolves approvals from
      `approvals.cron_mode`; `approvals import-allowlist` imports
      `command_allowlist`.
    - [x] Consult imported grants at approval time: the `terminal` tool matches
      `command_allowlist` entries (exact text or glob, gated by the compound-command check) and grants by pattern key and legacy alias.
    - [x] Port approval command-position and parser-budget guards: quote-aware shell lexing,
      wrapper/env-split/carrier payload analysis, heredoc blanking, full sudo-stdin walk,
      heredoc/eval deny projections, shell scan work bounds and the parser-budget
      `scan-incomplete` verdict (`crates/tools/src/terminal/{shell,guard}.rs`; tests
      `approvals_test.rs`, `terminal.rs`, shell/guard unit tests). `redact/text.rs` adds YAML,
      spaced-config, Python-repr, credential-store, PGP/PuTTY/base64-PEM, strict URL and
      form-body passes. Open: vault/secret-source registries, control-character-split tokens,
      Webapp/Signal passes, Telegram escape boundaries, Azure AccountKey and secret-reader/Helm
      references in redaction; see the remaining gaps at the end of this file.
  - [x] Enforce selected toolset scope before approval and replay blocked
    calls as ordinary tool results.
  - [x] Port `execute_code` with a persistent local Python session kernel and loopback tool
    RPC (`crates/tools/src/execute_code.rs`, `crates/exec/src/code.rs`): schema/approval gate,
    stdout head/tail cap and redacted spill, tool-call budget, blocked background params, env
    scrub, project/strict modes and `code_execution.*` config (`tools/tests/execute_code.rs`,
    `cli/tests/execute_code.rs`). Open: remote sandbox/file-RPC backends, gateway-lifecycle AST
    guard, stale-module warnings, interrupted-cell signalling and Windows watchdog/process-tree
    teardown.
  - [x] Port the bounded subagent runtime and `delegate_task` (`crates/runtime/src/subagent.rs`,
    `crates/tools/src/{delegate_task,delegation}.rs`): joined synchronous batches, depth/
    concurrency/iteration/timeout/summary limits, scoped child toolsets/workspace and durable
    lineage, output_schema correction retry, route inheritance/overrides and summary spill
    (`runtime/tests/subagent.rs`, `cli/tests/delegation.rs`). Open: background/independent
    completion delivery, live `delegate_task` actions list/steer/stop/continue, subagent RPC
    roster/tail events and resumable delegation.
  - [x] Port `hermes tools list|enable|disable --platform` and the bare/`--summary` report:
    registry-backed validation, the port's default CLI toolsets, comment-preserving
    `platform_toolsets.<platform>` writes, and per-platform summaries.
  - [ ] Port the interactive `hermes tools` configuration UI, provider post-setup hooks and
    upstream platform-scoped toolset restrictions.
  - [ ] Port path and backend execution scope and remaining toolsets.
    - [x] Extract command execution into `hermes-exec`: the `ExecBackend` contract (run with
      timeout, background spawn, signal, stdin, cwd mapping, cleanup), a backend registry keyed
      by `terminal.backend` (local + Docker implemented; upstream-known but unported names fail
      explicitly and unknown names use upstream's `Unknown environment type`), bounded output
      capture, and the background process registry moved out of `hermes-tools`.
    - [x] Port the Docker execution backend (`crates/exec/src/docker.rs`): hardened long-lived
      container (`--cap-drop ALL`, no-new-privileges, tmpfs/resource limits), workspace/sandbox
      mounts, env forwarding, network contradiction refusal, security modes, reuse/cleanup/reaper
      and requirement errors (`docker.rs` fake-CLI tests). Open: SSH, Modal, Daytona and Vercel
      Sandbox backends, requirement-check reporting and surfacing unavailable reasons in
      doctor/startup.
    - [x] Port local PTY background sessions and process stdin/resize (`crates/exec/src/pty.rs`):
      controlling terminal at 30x120 with query responder, token-login PTY disable note, and
      `process_manage` stdin/resize (`terminal.rs`, `tests/terminal.rs`). Open: non-Unix PTYs,
      persistent shell state, spill files, notifications/watch/heartbeat and `processes.json`
      restart recovery.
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
    - [x] Port the remaining web backends: DDGS HTML search, xAI Web Search, OpenAI-native marker
      provider, keyless free-tier ring (anonymous Exa/Parallel MCP, Firecrawl cloud, Keenable)
      with `web.provider_tier` routing and one-shot rescue, and the managed Nous Tool Gateway
      (`crates/tools/src/web/{ddgs,xai,keyless,managed,backends}.rs`;
      `web/backend_tests.rs`). Open: `web.extract_char_limit`/`extract_timeout`, search subset
      toolset, HTTP `Interrupted` cancellation, `WEB_TOOLS_DEBUG`, DNS pinning at connect time
      and DNS-rebinding-safe fetches for non-Rust fetches.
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
    - [ ] Terminal gaps: SSH/Modal/Daytona/Vercel backends, persistent shell state, spill files,
      wait notifications and default `hermes-api-server` exposure (see the parity ledger).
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
    - [x] Port `lsp_diagnostics` and the LSP-dependent lint tiers: JSON-RPC client, server
      registry/config, workspace trust/root handling, diagnostic formatting/truncation,
      line-shift baseline filtering, managed Node env, and lint results on `write_file`/`patch`
      (`crates/tools/src/{lsp,lsp_diagnostics.rs}`; `lsp/tests.rs`, fake LSP server tests).
      Open: live-managed Node install tiers beyond the bounded env/install strategy.
    - [x] Port the document toolchain in `read_file`/`search_files`/`write_file`/`patch`:
      notebook/DOCX/XLSX/SQLite extraction, binary/secret-file and image placeholder handling,
      read tracking and missing-name repair, rewrite hints, FIFO/path guards and document-aware
      search (`crates/tools/src/{documents.rs,redact/text.rs,workspace.rs}`;
      `tests/document_toolchain.rs`). Open: PDF/legacy Office/ODF/RTF/EPUB anydoc conversion and
      remaining backend-specific file behavior.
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
  - [x] Port config gaps: per-version migrations (v12 floor through step 56) and retired-key
    removal, managed-scope config/.env pins, secret-reference writes to profile `.env`, `${VAR}`
    expansion, check diagnostics, live-gateway notification, terminal env bridges,
    scalar-as-one-item list slots, fresh-file edit bootstrap and config-show section order
    (`crates/cli/src/config_cmd.rs`, `crates/config/src/{managed,secret_refs,document,terminal}.rs`;
    `config_cli.rs` migration/managed/secret/env-bridge tests). Remaining: interactive required-key
    prompts, step 34 personality-catalog prompt scrub and managed-install service overlays.
  - [x] Read the `terminal` section's timeout, cwd, home_mode, lifetime_seconds,
    process_wait_auto_notify, client_env_passthrough and docker_mount_cwd_to_workspace;
    `terminal.timeout` drives the default command timeout, while the backend-dependent values
    await Docker/SSH/Modal and the wait-notification behavior.
  - [x] Port `hermes dump` setup summaries: version/OS/profile/home, model and provider, effective
    terminal backend, API-key presence with optional redacted prefixes, toolsets, MCP servers,
    memory provider, platforms, cron and skill counts, and user config overrides.
  - [x] Port dump's git provenance, credential-pool key detection, shell-only `.env` warnings,
    live/stopped gateway status and discovered plugin versions/sources (`dump_cli.rs` tests).
  - [x] Port `hermes completion bash|zsh|fish`: walk the live clap parser and print the
    upstream-style script, including top-level commands, subcommands and flags, and
    profile-name completion after `-p`/`--profile` and for profile actions that take a name.
    The profile directory is the upstream `~/.hermes/profiles` default; the selected Rust
    state directory is an open gap.
  - [x] Port `hermes backup --quick`: timestamped state snapshots under `state-snapshots/`
    with config.yaml, .env, sessions.sqlite3 and cron/jobs.json, a size manifest, atomic
    staging, label collisions and pruning beyond the quick retention limit.
  - [x] Port full backup/restore, uninstall, update verification/repair, project verify and
    supply-chain security audit (`docs/parity/PACKAGING_OPERATIONS_PARITY.md`): `hermes backup` full ZIP with
    manifest/hash/SQLite snapshot/exclusions/pruning, `hermes import`/`restore` validated atomic
    rollback restore (`backup_archive.rs`, `backup_cmd.rs`; `backup_cli.rs`); `hermes uninstall`
    guarded data/full/dry-run/typed-confirm plans (`uninstall_cmd.rs`; `uninstall_cli.rs`);
    `hermes update` injectable metadata/artifact check/plan/verify/apply/repair
    (`update_cmd.rs`; `update_cli.rs`); `hermes verify` recipe detection/phases/readiness/JSON
    (`verify_cmd.rs`; `verify_cli.rs`); `hermes security audit` OSV scan for pinned plugin/MCP
    requirements (`security_cmd.rs`; `security_cli.rs`). Remaining gaps (manifestless upstream
    zips/ZIP64/live restore coordination, OS wrapper/service/GUI uninstall cleanup, git/fleet
    update and signatures, detect_project_facts/evidence ledger, venv scan and parallel OSV) are
    listed in `docs/parity/PACKAGING_OPERATIONS_PARITY.md`.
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
  - [x] Port layered env and interpolation: python-dotenv `${VAR}`/`${VAR:-default}` expansion,
    profile `.env` > process env precedence, `.op.env`, project `.env` fallback/sibling-profile
    isolation, spawn-credential precedence and managed `.env` overlay; remaining raw env reads
    (terminal timeout/proxies/skills platform) resolve through the profile env
    (`crates/config/src/credentials.rs`; `profile_env.rs`, `config_cli.rs`). Open: external secret
    sources/vault backends, secret-store references beyond `${VAR}` and credentials stored
    directly in `config.yaml`.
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
  - [x] Import WAL snapshots, protocol sidecars (`anthropic_content_blocks`,
    `codex_message_items`) and session activity/compression state columns, preserving sidecar
    block/array content through replay (`sqlite/tests/session_import.rs`,
    `cli/tests/import_reasoning_replay.rs`).
  - [ ] Import multimodal content, Bedrock issuer stamps, remaining sidecars/columns and migrate
    profile and configuration state.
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
  - [x] Add provider model catalogs, default auxiliary models, model normalization,
    capability/context-length tables and reasoning effort vocabularies/clamps
    (`crates/providers/src/{catalog,catalog_data,aux_models,capabilities,context_lengths,provider_data,model_normalize}.rs`;
    `provider_catalog.rs`). Open: live catalog fetches/disk caches, Vertex/Bedrock/Azure adapters
    and native provider plugin callbacks.
  - [x] Wire request-time provider quirks and request traces: DeepSeek V4 thinking extras,
    LM Studio allowed-options probe cache, Ollama show/thinking probe, TokenHub effort, profile
    default headers, profile-declared effort vocabularies, OpenRouter/Nous extras, reasoning
    policy on all three adapters, max_tokens parameter mapping and in-memory RequestTrace
    (`crates/providers/src/{request_policy,request_trace,probes}.rs`;
    `cli/tests/provider_request_quirks.rs`, `providers/tests/provider_request_quirks.rs`). Open:
    runtime plugin callbacks/credential refresh hooks, live OpenRouter/Nous catalog fetch, Router
    disk mirror/background warmer, provider-derived runtime base URLs, provider
    default_max_tokens/fixed_temperature, user model.default_headers on auxiliary routes.
  - [x] Port credential pools (`crates/providers/src/pool.rs`): `auth.json` `credential_pool.<key>`
    entries, `credential_pool_strategies` (fill_first, round_robin, random, least_used), request
    counts, upstream exhaustion TTLs and reset times, dead entries and the 24 h prune, and rotation on
    401/402/429 inside every main model client (CLI, interactive `/model`, cron, gateway) with a
    one-shot refresh on an OAuth 401. Port `hermes auth add|list|remove|reset|refresh` and the Nous
    Portal device-code login and refresh-token grant (`crates/providers/src/oauth.rs`). `auth
    priority|status|logout|disconnect|upgrade` and Anthropic PKCE login are ported (#192); Codex
    device-code/loopback-PKCE login is ported (#210); `auth upgrade` is the plain Nous device-code
    sign-in. Open: seeding pools from env vars and singleton logins, cross-process pool lock, leases
    and `max_concurrent`, per-model cooldowns, error-body reasons/classifier verdicts (billing),
    shared Nous store/providers.nous singleton, Nous inference URL as route endpoint, JWT labels,
    OAuth for xAI/Qwen/MiniMax and other providers, pools for auxiliary/background-review clients,
    masked key prompt and plugin-provider dispatch.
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
  - [x] Port Codex OAuth (device-code and fixed-port loopback PKCE login, single-use refresh grant
    stored in the pool) and Responses request policy: endpoint routing/quirks, issuer stamping
    and cross-model/foreign-issuer drop, compaction items and message-item id replay, cache
    controls, profile-declared effort vocabularies, `reasoning.context`, xAI and
    profile-reasoning routes, the `invalid_encrypted_content` retry ladder and request-policy
    extras (`crates/providers/src/oauth/codex.rs`, `model/responses/route.rs`,
    `request_policy.rs`; `cli/tests/{codex_oauth,codex_responses_policy}.rs`, Responses unit
    tests). Open gaps are the provider request-policy caveats above (runtime plugin callbacks,
    live catalogs, Router disk mirror/warmer, provider-derived runtime base URLs, native
    Gemini/Vertex/Bedrock/Azure adapters, default_max_tokens/fixed_temperature, aux user
    default_headers).
  - [x] Place Anthropic Messages `cache_control` breakpoints (system and last three, or the tool-cache layout on `api.anthropic.com`), honour `prompt_caching.cache_ttl` (`auto`/`5m`/`1h`/off) and the route policy.
  - [x] Clamp Anthropic Messages cache TTL via route overrides inferred from the endpoint.
  - [x] Share upstream's empty / thinking-only response ladder (`agent/turn_empty_response.py::recover_empty_response`) across chat-completions, Anthropic and Responses (`model/truncation.rs::EmptyLadder`): a completed turn with no visible text and no tool call (reasoning-only via `reasoning_content`/`reasoning`, Anthropic `thinking` blocks, or an inline `<think>` block, or an empty reply) is retried with a request-only suffix on the tail user/tool message, never stored: one tool-results nudge when the tail is a tool message (not for inline thinking), then up to two thinking-only completion reminders. Previously chat-completions sent empty-content replies on and Anthropic failed thinking-only `end_turn`. Open: budgeted empty-response retries with jittered backoff and the deterministic-empty guard, fallback provider on exhaustion, housekeeping-tool reuse of prior content, machinery-turn quiet exit and the `(empty)` sentinel (exhaustion still ends as the existing `model returned an empty response` error), truly empty replies after the ladder are not retried.
  - [x] Port Anthropic extended thinking (`model/anthropic/thinking.rs`, `reasoning_replay.rs`): `_thinking_kwargs` from `agent.reasoning_effort` (adaptive `thinking`+`display: summarized`+`output_config.effort` for Claude 4.6+/unknown Claude/Kimi with xhigh to max on the 4.6 family; manual `budget_tokens` plus `temperature: 1` and `max_tokens >= budget + 4096` for legacy Claude and compat models such as MiniMax; none for Haiku through 4.5; `disabled`/`between_tools`/omitted off per family; nothing when no effort is configured), the `interleaved-thinking` beta header when thinking is on, buffered and streamed `thinking`/`redacted_thinking` parsing with `signature_delta`, sanitised blocks stored as `reasoning_details` (plus joined `reasoning`) and the ordered `anthropic_content_blocks` sidecar for signed thinking interleaved with `tool_use` (replayed in stored order, tool inputs re-sourced from the calls), replay through the existing per-route `_manage_thinking_signatures`, and a `RunawayStreamWatch` on thinking deltas (a runaway cuts the stream with the repetition copy). `with_reasoning` is wired in `providers.rs`, `cron_run.rs`, `gateway.rs` (`gateway_thinking`) and `/model` switches (`ChatModel::set_name`). Open: reasoning display (no reasoning turn event exists; needs a `show_reasoning` config key, a reasoning channel on `TextOutput` for all three adapters and CLI rendering, so not done with the nudge port), the other `_COMMON_BETAS` and the Bedrock/OAuth betas, `thinking_timeout_guidance`, rejected-signature recovery, Bedrock-minted reasoning filtering, summary calls carry no thinking.
  - [x] Resolve profile `agent.reasoning_overrides` against the selected model for Responses requests.
  - [x] Port prompt-cache lifecycle remainder: adaptive `auto` 1h upgrade, provider-name/route TTL
    ceilings and learned per-route behavior, custom-provider `prompt_caching` capabilities,
    context witnesses/clock and economics, stable system-prefix splits, keep-alive replay and the
    bounded cache warmer (`crates/providers/src/prompt_cache.rs`,
    `prompt_cache_lifecycle/*`; tests `prompt_cache/tests.rs`,
    `prompt_cache_lifecycle/tests.rs`). Anthropic transport wires cache route/ceilings/static
    prefix, and interactive `/model` wires the adaptive tier upgrade. Open: host response-path
    wiring for clock/route-store recording and the warmer timer loop (the lifecycle modules are
    transport-agnostic); Responses cache quirks listed in provider request-policy caveats.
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
  - [x] Port system-prompt rebuild conditions: runtime identity lines (model/provider/session/cwd),
    refresh epochs, compression rebuilds and stored `tools[]` pinning/restoration across CLI,
    gateway and cron (`crates/gateway/src/session_prompt.rs`, `crates/sqlite/src/tool_pin.rs`;
    `refresh_prompts.rs`, `sqlite/tests/prompt_refresh.rs`). Open: seeded-prompt retention path
    and drift log line noted in parity.md.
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
  - [x] Finish context compaction stubs and cleanup: specialized stubs for browser/web/delegate/
    execute_code/skill/vision/clarify/cronjob and generic fallback, duplicate-result
    back-references, image stripping/retirement and byte-exact archive-before-stub pointers with
    cleanup on rejected commits (`crates/runtime/src/compaction/*`;
    `runtime/src/compaction/{summarize,archive,media}.rs` tests, `runtime/tests/compaction.rs`).
    Remaining compaction caveats remain the lean-strategy/legacy/micro/native list in parity.md.
  - [x] Classify summary failures by typed class and HTTP status carried from the provider adapters,
    retry once on the main model after a distinct `auxiliary.compression.model` fails, back off after a
    structural no-op, skip the summary call after two fallbacks in a row or a feasibility strike, and
    record usage for summary calls that fail after a response.
  - [x] Route `auxiliary.compression` to its own endpoint: non-`auto` named providers (`openai`, `anthropic`, `openrouter`, or any with a `base_url`), a distinct `base_url` and `api_key`/`key_env`, `api_mode` or URL-inferred api mode, and usage billed under the auxiliary model and endpoint, keeping the main-model retry.
  - [x] Named custom providers (`providers:` dict and legacy `custom_providers:` list) as the main model route (`model.provider`, CLI chat, gateway, cron) and as `auxiliary.compression.provider`: alias matching, `base_url`/`url`/`api`, `api_key`, `key_env`, `api_mode`/`transport`, default model, `extra_headers`, `enabled: false`, and upstream's key order and `no-key-required` placeholder.
  - [x] Port the remaining auxiliary provider registry: OAuth/pool providers, `key_cmd` minting
    with TTL cache, custom `extra_body`/TLS (`ssl_ca_cert`/`ssl_verify`) and
    `session_affinity_header`, `inherit_from` plugin auxiliary-task defaults (with permission
    gating) and `key_cmd`/pool/affinity wiring for compression and background review
    (`crates/config/src/auxiliary_task.rs`, `crates/providers/src/{auxiliary,key_cmd,tls}.rs`;
    `cli/tests/{custom_provider,compaction}.rs`). Open: remaining auxiliary task callers beyond
    compression/background review and live plugin-registered tasks.
  - [x] Send compaction summary requests through the Anthropic Messages and
    Responses adapters (upstream request body per api_mode, tool history as
    text on Messages) and compact gateway turns with the profile's
    `compression.*` settings.
- [ ] **Gateway, scheduling, and protocols.** Port session ownership, messaging
  adapters, gateway APIs, stdio and WebSocket JSON-RPC, ACP, cron, and PTY
  transport. Verify auth, framing, delivery, duplicate suppression, and restart.
  - [x] Port the durable delivery-obligation ledger store and redelivery policy
    (`SqliteDeliveryLedger`, `crates/gateway/src/delivery.rs`): pending → attempting →
    delivered/failed/abandoned rows, attempt cap, retry times, interrupted/stale recovery,
    owner-pid/process-start liveness, claim/adoption sweeps, redelivery markers (recovered/
    reconnected/flood), flood retry parsing, reconnect-only and dead-target filtering, and
    backoff tiers (`delivery_ledger` and `delivery` unit tests). Open: default router still refuses
    live platform sends (transports not wired to senders), cron delivery_queue handoff and some
    upstream settlement edge cases; see docs/cron-scheduler.md.
  - [x] Port the transport-independent delivery chunker in `hermes-gateway` (`chunking`)
    (`gateway/platforms/base_chunking.py` and its helpers): fence close/reopen with the
    language tag, retreat out of inline code spans and open Markdown links, move a table
    that fits to the next chunk or split between rows with header repetition, keep fenced
    pipes as code, `(1/3)` indicators, and UTF-16 measurement for Telegram. Also the
    `split_text_fence_aware` paragraph-atom and newline-preferred modes, `greedy_pack_blocks`,
    fence balancing and streaming-fence merging.
  - [x] Cron job management (create/edit/remove/pause/resume/run/cancel/incidents/notepad) with the upstream jobs lock; see parity.md "Cron job management". Open: incident `alerted` delivery and agent.log lines.
  - [x] Port the model-facing `cronjob_manage` tool and `cronjob` toolset over the profile
    `cron/jobs.json` with upstream argument validation, prompt scan, skills/script/no-agent/
    monitor/context_from/delivery fields and jobs lock (`crates/tools/src/cronjob_manage.rs`;
    `tools/tests/cronjob_manage.rs`, `cli/tests/gateway.rs`). Manual `run` queues for the next
    scheduler tick; non-local delivery is refused until a live sender is wired.
  - [x] List cron jobs from the selected profile without activating scheduling.
  - [x] Expand standard named schedules such as `@daily` into five-field cron expressions.
  - [x] Propose missing next-run recovery for normalized one-shot and interval jobs.
  - [x] Calculate uncached recurring cron grace for supported cadence cases.
  - [x] Recognize three-letter month and weekday names in supported cron expressions.
  - [x] Verify the stored occurrence of a supported numeric cron job before an explicit prompt-only run.
  - [x] Add persistent, explicitly released per-job claim groundwork; scheduler integration and Python recovery parity remain open.
  - [x] Add an explicit, opt-in `hermes cron tick` single pass: stale-claim recovery, grace and missed-run handling, durable claims, prompt-only execution, `jobs.json` outcome and advancement. This single-pass command remains prompt-only; the opt-in daemon below owns the loop, execution ledger, scripts/skills/toolsets and delivery.
  - [x] Port the explicit opt-in cron scheduler daemon (`hermes cron daemon`, requires
    `--enable-scheduler-daemon --confirm-python-scheduler-stopped`, finite `--max-iterations`,
    per-profile lock): durable execution ledger (`cron/executions.db`) and claim fencing,
    missed/grace/catch-up booking, prompt/script/no_agent jobs, attached skills and toolsets,
    delivery through `DeliveryRouter::deliver_cron` + ledger with retry/backoff, quota hold and
    unreachable ladders, live cancel/SIGTERM shutdown, ESTOP/lifecycle guards and redacted script
    execution (`docs/cron-scheduler.md`; `cli/tests/cron_daemon.rs`, `cron_scheduler.rs`,
    `cron_script.rs`, `sqlite/src/cron_executions.rs`, `gateway/src/delivery.rs`). Open: live
    platform sender bridge for standalone daemon, delivery_queue handoff, monitor/context_from
    archives/model pins, MCP toolset merge, script bootstrap/env overlay, parallel workers,
    gateway ticker and agent.log logging.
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
  - [x] Port the gateway API sessions/jobs/capabilities/room-grant surface (#236):
    `/api/sessions` CRUD/messages/fork/chat/chat-stream/model-lock over
    `crates/sqlite/src/session_resources.rs` with deleted-id fence and dashboard
    compatibility; `/v1/capabilities`; `/api/jobs` CRUD/actions and `/api/cron/fire`;
    `/v1/room-members/*` invitation/grant/refresh/revoke/run-close with HMAC grants,
    shared-state reservations/revocation and scoped run dispatch
    (`crates/gateway/src/api_server/{sessions,cron_api,rooms,surface_tests}.rs`,
    `crates/sqlite/src/hosted_rooms.rs`; `surface_tests.rs`). Open: full hosted-room driver/log,
    ES JWT algorithms for Chronos fire, session authority behind clarify/resolve-unknown and
    dashboard parity caveats in `crates/gateway/DASHBOARD_PARITY.md`.
  - [x] Port Responses API routes and profile prefix (#223): `POST/GET/DELETE /v1/responses`
    with buffered/SSE turns, durable `response_store.db` snapshots/conversation pointers/keyed
    idempotency, `previous_response_id` chaining/inherited instructions, streamed approvals
    through `/v1/runs/{id}/approval`, and `/p/<profile>/` stripping/foreign rejection
    (`gateway/src/api_server/responses.rs`, `sqlite/src/response_store.rs`;
    `cli/tests/gateway_responses.rs`). Open: canonical admission settlement and upstream
    response-store lookups noted in `response_store.rs`.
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
  - [x] Port the Discord platform core and extensions (`crates/gateway/src/discord.rs`,
    `discord/interactions.rs`, `media.rs`): Gateway v10 WebSocket/REST text transport, mention/
    channel/role gates, attachments/inbound cached media, multipart uploads, edits/streaming
    drafts, reactions/lifecycle, approval/slash/clarify components and interaction envelopes
    (`discord/tests.rs`, `gateway_telegram.rs` patterns). Open gaps: auto-threading/history
    backfill/forum/voice/allow_bots/command registry/proxies/liveness/recovery ledger and live
    approval waiter binding (docs/parity/PLATFORM_EXTENSIONS_GAPS.md).
  - [x] Port the Slack platform core and extensions (`crates/gateway/src/slack.rs`,
    `slack/block_kit.rs`, `slack/interactions.rs`, `media.rs`): Socket Mode transport, mrkdwn
    conversion/chunking, Block Kit renderer/sanitizer and fallback, approval/clarify/slash-confirm
    cards, block-action/slash envelopes, native streaming drafts, reactions, media
    download/upload policy/CDN allowlist, forwarded messages and reaction triggers
    (`slack/tests.rs`). Open gaps: model-picker/vault actions, thread hydration, multi-workspace,
    proxies, app-token lock, stream-finalize edge case and live approval waiter binding
    (docs/parity/PLATFORM_EXTENSIONS_GAPS.md).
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
  - [x] Port the bounded MCP client core and remote transports (`crates/tools/src/mcp/*`):
    stdio + Streamable HTTP + legacy HTTP+SSE, config interpolation/env/filters, initialize/
    paginated `tools/list`/`tools/call`, schema normalization/collision/builtin-name guard,
    trust/approval policy, OAuth token store + refresh, client cert/TLS/proxy/strict-redirect
    validation, reconnect/retry, and CLI `mcp add|test|configure` live probe/tool selection
    (`tools/tests/{mcp_client,mcp_http}.rs`, `cli/tests/mcp_add_remove.rs`). Open: interactive
    OAuth login/DCR/PKCE, sampling/elicitation, resources/prompts/utility tools, schema caching,
    long-lived multi-server supervision and `--preset`.
  - [x] Add bounded plugin host and external Python worker bridge (#233): manifest discovery/
    validation/selection/dependency order, explicit `plugins.isolation: host` worker with
    protocol-v1 handshake/timeouts/cancel/restart budget/empty-env secret scoping, PluginContext
    registration bridge, tool policy (collision/override/allowlist/trust/approval) attached to
    `Tools`, and fail-closed lifecycle hook dispatch (`crates/tools/src/plugins/*`,
    `GAPS.md`; `tools/tests/plugins_host.rs`). Open: in-process Python plugins, entry-point/
    project plugins, full bidirectional host protocol and other PluginContext surfaces, turn-loop
    hook invocation, install/update/pack/doctor CLI, sandbox/process-group isolation, timeout
    disable semantics and result normalization (crates/tools/src/plugins/GAPS.md).
- [ ] **Client rewrites.** Port the TUI, dashboard, and desktop shell using the
  agreed Rust stack. Verify shared sessions, input, accessibility, terminal
  behavior, and recovery through normal entry points.
  - [x] Add the bounded TUI JSON-RPC gateway core (`crates/rpc`): JSON-RPC 2.0 envelopes and
    contract key validation, stdio + loopback/WebSocket transports, bounded outbound mailboxes,
    per-session replay ring/seq, implemented session/prompt/gateway/client methods, and the
    profile-backed runtime turn adapter (`crates/rpc/src/*`; `tests/gateway.rs`). Open methods
    and behavioral gaps are tracked in `crates/rpc/GAPS.md`.
  - [x] Add the bounded Ratatui TUI client (`crates/tui`): stdio/WebSocket/in-process attach,
    transcript/streaming/tool rows, sessions/new/resume/status/stop, multi-line composer,
    slash palette, server-request prompt cards and bounded reconnect/replay recovery
    (`crates/tui/src/*`; `tests/app_tests.rs`, `tests/loopback.rs`). Open upstream UI/theme/
    markdown/attachments/voice/etc. gaps are tracked in `crates/tui/GAPS.md`.
  - [x] Add bounded web dashboard auth/JSON API/embedded client/SSE chat (#235):
    token/cookie/CSRF/host-guard gate, login/logout/ws-ticket/providers, status/config/env/
    model/tools/skills read-only APIs, session listing/messages/stats, SSE session chat, and
    embedded HTML/CSS/JS client (`crates/gateway/src/api_server/dashboard/*`;
    `cli/tests/gateway_dashboard.rs`). Open WS/PTY/console, OAuth/OIDC, writes/uploads/cron UI,
    plugins/themes/assets and session mutation details are tracked in
    `crates/gateway/DASHBOARD_PARITY.md`.
- [ ] **Packaging and operations.** Port supported install, update, repair,
  service, and uninstall flows for Linux, macOS, Windows, WSL2, and Android/Termux
  where applicable. Port release tooling, documentation, and evals.
- [ ] **Release verification.** Reconcile the inventory against the pinned
  upstream tree. Close all in-scope gaps and run end-to-end, upgrade, migration,
  rollback, safety, and performance checks on applicable targets.
  - [ ] Verify macOS Arm64 release builds and tests. PR CI uses the hosted
    macOS Intel runner after the Arm64 runner timed out waiting for capacity.

## Misc CLI follow-ups

- Model catalog and picker: offline provider/model catalog, aliases, capability and context tables exist (`crates/providers/src/catalog.rs` etc.), but upstream's interactive `hermes model` picker (`subcommands/model.py`, `main.py:select_provider_and_model`, Nous login flags), `moa configure` (`moa_cmd.py:_cmd_configure`, `_pick_slot`), `fallback add` (`fallback_cmd.py:cmd_fallback_add`) and live `/v1/models` catalog remain open; `hermes model` stays a partial non-interactive summary.
- `skills opt-out --remove` / `opt-in --sync` (`skills_hub.py:do_opt_out`, `do_opt_in`) need the bundled-skill manifest and sync (`tools/skills_sync_bundled_ops.py`), which the port lacks.
- `plugins`: the bounded external Python plugin host is ported (#233), but install, update, update-all, search, browse, doctor, check-updates, adopt, trust-update-url, pack install (`plugins_cmd_install.py`, `plugins_cmd_update.py`, `plugins_cmd_catalog.py`, `plugin_packs.py`), in-process Python plugins, project/entry-point discovery and a line-by-line audit of the ported `plugins` subcommands remain open.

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

- [ ] Approvals, hooks, webhook and MCP config commands: `approvals suggest|test`, `hooks list|test|revoke|doctor`, `webhook subscribe|list|remove|test` and `mcp add|remove|test|configure` are ported with upstream output (see the parity ledger). The shell command-position walk, heredoc/eval deny projections, parser-budget `scan-incomplete` verdict and additional redaction passes are ported in #225; MCP live probe/tool discovery/selection and remote transports/OAuth refresh are ported in #218/#232. Open: interactive MCP OAuth login/DCR/PKCE and presets; remaining `redact_sensitive_text` passes (vault/secret-source registries, control-character-split tokens, Webapp/Signal link and phone passes, Telegram escape boundaries, Azure `AccountKey`, `$(secret-reader)`/Helm references); `file_read`/`code_file`/`secret_file` mode distinctions; managed-install overlays; and remaining MCP session/sampling/elicitation features.
