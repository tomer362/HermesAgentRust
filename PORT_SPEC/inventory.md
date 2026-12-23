# Upstream inventory and coverage audit

Reconciled audit of the pinned upstream (`403e21026342e4fb5856fee10926213e10b9e678`)
against `dev/port` at `a2ea32d` plus the MCP session and toolset changes that follow it. The checklist in [TODO.md](TODO.md) was grown
feature by feature from the turn loop outward, and the merged post-#196 work is
now reflected in the ledger and the TSVs below. Every row still has to reach
"done" (or an explicit human scope decision) with parity evidence before the
port is complete. Bounded rows remain `partial` with their gaps in notes and in
[parity.md](parity.md).

## Scale

| | Upstream | Rust port |
| --- | --- | --- |
| Python (non-test) | ~1.20M lines | — |
| TypeScript clients (`ui-tui`, `web`, `apps/shared`, installer) | ~226k lines (+ desktop) | 0 |
| Rust | — | ~223k src + ~68k tests (290k total, 158 test files) |
| Model-facing tools | ~45 | 19 registered (plus plugin/MCP tools at runtime) |
| CLI subcommands (`hermes_cli/subcommands`) | 55 | TSV: 325 rows (48 done, 149 partial) |
| Slash commands | ~95 | TSV: 106 rows (21 partial) plus local registry |
| Messaging platforms | 22 + API server + webhooks | API server, Telegram, Discord, Slack (all bounded/partial); dashboard API |
| Model provider plugins | 37 + auth flows | ~42 profile data entries, 3 wire adapters, Codex/Nous/Anthropic OAuth, custom providers |

## Coverage by subsystem

Status: **none** (no code, no checklist item), **gap** (checklist exists but
little code), **partial**, **done**.

### Agent core (`run_agent.py`, `agent/`, ~180k)

| Area | Upstream | Status |
| --- | --- | --- |
| Turn loop, durability, tool batches | `conversation_loop`, `turn_*` | partial |
| Context compaction | `context_compressor*` (290k file) | partial (lean strategy, tool stubs/dedup/images/archive pointers ported; legacy/micro/native etc open) |
| Truncation, repetition, empty-response ladders | `turn_truncation`, `turn_empty_response`, `repetition_guard` | partial |
| Auxiliary client (all aux tasks, fallback, health, rate-limit backoff, structured output, stream watchdog) | `auxiliary_client.py` (427k) + 20 modules | partial (compression/background review callers; OAuth/pool/key_cmd/TLS/extra_body/inherit_from ported; other tasks open) |
| Provider fallback chains and credential pools | `agent_init_fallback`, pools | partial (pools, Codex/Nous/Anthropic OAuth; fallback chains open) |
| Account usage, billing views, Nous account usage | `account_usage*`, `billing_*` | partial (usage command subset) |
| Subagents / `delegate_task` | `agent/subagents/` (9.4k), `plugins/delegation` | partial (synchronous joined runtime + delegate_task; background/live controls open) |
| Checkpoints and `/rollback` | `agent/checkpoints/` | partial (maintenance/prune; rollback/rewind separate) |
| LSP diagnostics | `agent/lsp/` | partial (stdio client/service/lint tiers; fake-server tested) |
| Secret sources, vault backends, redaction | `secret_sources/`, `vault_backends/`, `redaction/` | partial (expanded redaction; vault/secret sources open) |
| Proxy sources | `proxy_sources/` | none (Docker egress status/section only) |
| Prompt cache lifecycle | `prompt_cache_lifecycle/` | partial (policy/lifecycle modules ported; host warmer/route-recording wiring open) |
| Monitoring, completion notices, verify | `monitoring/`, `completion_notices/`, `verify/` | partial (verify CLI, doctor live probes, session refresh prompts; OTLP/notices open) |
| Coding context, context breakdown | `coding_context`, `context_breakdown` | partial (`/context`) |
| Pet | `agent/pet/` | none |
| Background review | `background_review.py` | partial |
| ACP client and OpenAI bridge | `acp_client`, `acp_openai_bridge` | none |

### Providers and auth (`plugins/model-providers`, `hermes_cli/auth*`, ~600k)

| Area | Status |
| --- | --- |
| Chat Completions, Anthropic Messages, Responses wires | partial |
| Bedrock adapter (`bedrock_adapter.py` 94k) | partial (gaps in docs/parity/NATIVE_PROVIDER_ADAPTERS_PARITY.md) |
| Azure Foundry / Azure identity | partial (gaps in docs/parity/NATIVE_PROVIDER_ADAPTERS_PARITY.md) |
| Codex runtime + OAuth (`codex_runtime`, `auth_codex*`) | partial (device-code + loopback PKCE OAuth, Responses request policy/issuer/retry ladder ported; Codex runtime remainder open) |
| Nous portal auth (device flow, refresh), credential pools, `hermes auth` | partial (device flow, pools, auth subcommands, Anthropic/Codex OAuth; env seeding/leases/other providers open) |
| Anon auth, OAuth grants store, PKCE plugin | partial (Anthropic/Codex PKCE; anon guest mint/handoff and grants store open) |
| xAI, Qwen OAuth, MiniMax, Z.ai/Kimi, OpenRouter auth flows | partial (xAI, Qwen, MiniMax and OpenRouter in `hermes auth`; Z.ai/Kimi open) |
| 37 provider plugins (deepseek, fireworks, google/vertex, huggingface, lmstudio, ollama-cloud, nvidia, together-style hosts, router, …) and their model catalogs, quirks and capability flags | partial (profile data, catalogs, capability/context tables, DeepSeek/LM Studio/TokenHub/profile quirks; native Vertex/Bedrock/Azure and dynamic plugins open) |
| Model picker, model catalogs, capability/context-length tables | partial (offline catalogs/tables ported; interactive picker and live catalogs open) |

### Tools (`tools/`, plugins, ~83k)

| Area | Status |
| --- | --- |
| read_file, write_file, patch (V4A), search_files, terminal, process, todo, memory, skills_*, web_* | partial–done (document toolchain, all web backends, Docker/PTY, LSP lint integration) |
| clarify | partial (schema/CLI stdin prompt; gateway/TUI transports open) |
| execute_code (code kernel, RPC, remote kernel) | partial (local persistent Python kernel + tool RPC; remote backends/AST guard open) |
| delegate_task | partial (synchronous joined subagents, scopes/lineage/schema; background actions open) |
| session_search | done (FTS5 discovery/hydration, scroll/read/search-in-session/browse/lineage) |
| cronjob_manage | partial (full tool surface over jobs.json; manual run queues; delivery sender gap) |
| lsp_diagnostics | partial (stdio LSP service/tool and lint tiers; managed install tiers open; generator row absent) |
| send/react/message tools (`message_agent`, platform tools) | gap (tools ported, but no session attaches a platform messenger) |
| vision_analyze, video_analyze | partial (opt-in toolsets) |
| image_generate (9 backends), video_generate (4) | partial (opt-in toolsets; gaps in docs/parity/MEDIA_SPEECH_PARITY.md) |
| text_to_speech, transcription (`speech/`) | partial (opt-in toolsets) |
| browser (CDP, browser-use, browserbase, firecrawl, vault, dialog) | partial (opt-in toolsets; gaps in docs/parity/BROWSER_COMPUTER_USE_PARITY.md) |
| computer_use (cua) | partial (opt-in toolset) |
| kanban tools | partial (opt-in toolset and dispatched workers; no production goal judge) |
| MCP client (discovery, OAuth, elicitation, tool agent) | partial (stdio + Streamable HTTP + SSE, tools list/call, interactive OAuth, schema/collision/trust; offered in chat, gateway, RPC, cron, workers and subagents; no trust prompt, sampling or elicitation in sessions) |
| deferral, arg coercion/validation, fuzzy match, file read tracking, write guards | partial (approval shell parser/guards expanded) |
| Tool registry, toolsets, toolset distributions, capability checks | partial (registry/Tool trait + 11 toolsets; platform distributions/includes partial) |

### Terminal backends (`terminal_backends/`, ~18k)

Local, Docker and local PTY backends behind the `hermes-exec` `ExecBackend` trait
(`crates/exec`) with background process registry and Docker hardening/ownership/reaper.
SSH, Modal, managed Modal, Daytona, Vercel sandbox, sudo/askpass, file sync,
process-registry restart checkpoints and WSL: **none**. Docker/PTY tests use fake
CLI/Unix surfaces rather than live daemons.

### Persistence (`persistence/`, `hermes_state*`, `sqlite_support`, ~110k)

Session store, approvals, import (including WAL/sidecars/state columns), response store,
run idempotency/events, delivery ledger, cron claims/executions and hosted-room reservations:
partial. Authority, workers, housekeeping, retention (`session_retention`), rescue, lineage
adoption, storage limits and user copy: **none**.

### Gateway (`gateway/`, ~150k) and platforms (`plugins/platforms`)

| Area | Status |
| --- | --- |
| OpenAI-compatible API server: chat, sessions, jobs, capabilities, responses, idempotency, tools | partial (sessions/jobs/capabilities/responses/room grants ported; gaps in DASHBOARD_PARITY.md) |
| API server runs, response store, profile prefix, cron routes, memory sessions, room dispatch | partial (durable run events/retention/cap, response store, profile prefix, cron jobs/fire JWT, room grants; full hosted-room driver/ES JWT/session authority open) |
| Inbound router, busy/queue (interrupt, queue), session keys and routes, `/new` | partial |
| Goals, auto-resume, heartbeat, idle exit, restart, drain, housekeeping (`run*.py`, 1M+ chars) | none |
| Authorization (allowlists), DM pairing | partial |
| Owner identity, approval actor, access policy | partial (session authority behind clarify/resolve-unknown open) |
| Delivery, delivery ledger, outbound, mirror, response filters, chunking, media fetch/policy/cache | partial (ledger liveness/claims/redelivery, chunker, media policy/cache ported; live outbound senders/mirror/queue handoff open) |
| Platforms: telegram (text core) | partial |
| Platforms: discord, slack | partial (core + media/streaming/interactions/reactions extensions; gaps in docs/parity/PLATFORM_EXTENSIONS_GAPS.md) |
| Platforms: whatsapp cloud, signal, matrix, mattermost, teams, email, sms | partial (tested against fakes only) |
| Platforms: whatsapp (bridge), google_chat, irc, line, ntfy, simplex, bluebubbles, buzz, photon, raft, a2a | none |
| Webhooks (ingress, coalesce, filters, MCP events) | partial (gaps in docs/parity/WEBHOOK_EMAIL_SMS_PARITY_NOTES.md) |
| MS Graph webhook | none |
| Hosted rooms (~40 modules), kanban watchers, relay, control socket | partial (room-member grants/reservations/run scope; full hosted-room driver/log and watchers open) |
| Bot loop guard, bot chain, peer notices | none (partial allowlist/interaction authz helpers only) |

### Scheduling (`cron/`, ~23k)

Listing, schedule math, tick, `cronjob_manage`, execution ledger, explicit opt-in
daemon, delivery integration, quota/unreachable ladders and scripts/skills/no_agent/toolsets:
partial (`docs/cron-scheduler.md`). Live standalone platform sender bridge, delivery_queue handoff,
monitor/context_from archives/model pins, MCP toolset merge and cron providers (chronos API) remain
open.

### CLI (`hermes_cli/`, ~350k, `cli.py`)

Ported subcommands (partial unless noted in TSV): chat, transcript, compaction, import/restore,
import-session, sessions, approvals, profile, gateway, cron (incl. opt-in daemon), mcp
(add/list/remove/test/configure), skills, pairing, auth (pools/OAuth), config, status, doctor,
debug, dump, logs, memory, completion, backup, uninstall, update, verify, security audit,
hooks, webhook, pairing, bundles, checkpoints, clipboard, fallback, moa, model summary,
monitoring, prompt-size, usage, insights, skin, migrate xai, plugins (ported CLI set).
**None/unported**: acp, login/logout, browser, codex_runtime, computer_use, connectors, console,
curator, dashboard/gui, egress management, journey, pause/peer/pets, secrets/vault, setup,
slack, webapp, whatsapp, worktree; `plugins install/update/search/browse/doctor/adopt/...` open.

Classic CLI rendering (banner, status bar, modal, footer, render, process dock,
inline images, skins, i18n/locales): **none** (plain line REPL).

### Clients and protocols

| Area | Status |
| --- | --- |
| `tui_gateway` JSON-RPC over stdio/WebSocket (~52k) | partial (`crates/rpc`: transport/envelope/replay/18 methods + profile backend; ~131 methods and server-request/auth gaps in `crates/rpc/GAPS.md`) |
| `ui-tui` terminal client (~127k TS) | partial (`crates/tui`: bounded Ratatui client with streaming/tools/sessions/prompts/reconnect; gaps in `crates/tui/GAPS.md`) |
| `web` dashboard + PTY (~71k TS), `hermes_cli/web_routers` | partial (dashboard auth/API/embedded client/SSE chat in `crates/gateway/src/api_server/dashboard`; gaps in DASHBOARD_PARITY.md) |
| `apps/desktop`, `apps/shared` | none |
| ACP adapter (`acp_adapter/`, `hermes-acp`) | none |

### Extensions and operations

Bounded plugin host/manifest/external Python worker, dashboard token auth, backup/restore,
uninstall safety plans, update verification/apply, project verify and security audit are
partial (see `crates/tools/src/plugins/GAPS.md`, `docs/parity/PACKAGING_OPERATIONS_PARITY.md`, and
`crates/gateway/DASHBOARD_PARITY.md`). Memory-provider/context-engine/config-backend plugins,
bundled plugin catalog/install, skills hub/curator, optional skills/MCPs,
installer/launchers/service management, startup watchdog, logging, docker/nix packaging, evals,
batch runner and trajectory compressor remain **none/partial** as recorded above.

## Machine-checked inventory

The inventory is data in [`inventory/*.tsv`](inventory/), generated from the
pinned upstream by `scripts/inventory/generate.py` (Python 3 stdlib only; it
parses with `ast`/text and never executes upstream code). Columns:
`id`, `kind`, `upstream_source`, `status`, `port_ref`, `notes`. Status is one of
`done`, `partial`, `gap`, `none`, `out_of_scope`; `port_ref` is a Rust path or
TODO item and must be set for `done`. Statuses are reconciled by hand against the merged code and tests: `done` means the bounded
Rust contract is tested (currently a small set: `session_search`, `ping`,
`session.events.{since,stats}`, and several exact CLI subcommands), `partial` means tested code
exists with explicit gaps in the notes/ledger, `gap` includes code that no session can use yet,
and `none` means no behavior yet. A tool counts as `partial` or `done` only with a
"reachable from: ..." note naming the sessions that offer it; the inventory test enforces this. Pure
name-matched env/config rows were demoted to `none` where unread; read/wired rows stay
`partial` with concrete notes. `none` rows in tools, slash commands, CLI subcommands and
providers carry the upstream module and dependency hints. Nothing is `out_of_scope`; scope
decisions belong to humans. The generator's extraction does not emit a row for every upstream
registration (for example `lsp_diagnostics` appears in `tools/toolsets.py`-independent code), so
the prose ledger remains authoritative for those rows.

```sh
# regenerate (preserves hand-edited status/port_ref/notes, merged by id)
python3 -I scripts/inventory/generate.py /path/to/hermes-agent-upstream
# fail when the pinned upstream has ids missing from the TSVs (needs the checkout)
python3 -I scripts/inventory/generate.py /path/to/hermes-agent-upstream --check
```

`crates/config/src/schema_sections.rs` is generated from upstream `DEFAULT_CONFIG` by
`python3 -I scripts/config_schema/generate.py` (stdlib only; parses upstream with `ast`,
never imports it; `--upstream DIR` overrides the pinned checkout). Run it with
`--check` to fail when the committed file is stale.

`cargo test -p hermes-contracts --test inventory` validates every TSV (valid
status, unique ids, `done` rows have a `port_ref`) without the upstream
checkout. Counts at generation:

| File | Rows | done | partial | gap | none | out_of_scope |
| --- | --- | --- | --- | --- | --- | --- |
| `cli_subcommands.tsv` | 325 | 48 | 157 | 0 | 120 | 0 |
| `config_keys.tsv` | 227 | 0 | 224 | 0 | 3 | 0 |
| `env_vars.tsv` | 626 | 0 | 45 | 0 | 581 | 0 |
| `gateway_routes.tsv` | 386 | 0 | 66 | 0 | 320 | 0 |
| `platforms.tsv` | 24 | 0 | 12 | 0 | 12 | 0 |
| `plugins.tsv` | 102 | 0 | 0 | 0 | 102 | 0 |
| `providers.tsv` | 103 | 0 | 71 | 0 | 32 | 0 |
| `rpc_methods.tsv` | 148 | 3 | 29 | 0 | 116 | 0 |
| `slash_commands.tsv` | 106 | 0 | 21 | 0 | 85 | 0 |
| `tools.tsv` | 63 | 1 | 46 | 10 | 6 | 0 |
| `toolsets.tsv` | 674 | 1 | 41 | 1 | 631 | 0 |

Refreshed after `6acfe13` for tools, toolsets, platforms, RPC methods, providers, and the CLI
subcommands and gateway routes that gained code. Slash commands, config keys, env vars and
plugins were **not** re-audited and may understate the port. Rows added in this refresh record
that code exists and what reaches it, not a fresh line-by-line comparison with upstream.
Re-run the inventory test after editing any TSV; the counts before this refresh were taken at `6acfe13`.

Row kinds: `tools.tsv` registry registrations, schema dicts and tools named by
toolsets (kanban and `message_agent` register dynamically); `toolsets.tsv`
toolsets, `toolset-tool:`/`toolset-include:` membership and batch
distributions; `cli_subcommands.tsv` nested parsers and aliases;
`slash_commands.tsv` `CommandDef` entries and aliases; `config_keys.tsv`
uncommented and commented-example keys of `cli-config.yaml.example`;
`env_vars.tsv` names read via `os.environ`/`getenv`/`get_env_value` plus
`.env.example`; `providers.tsv` provider plugins, profiles and `hermes_cli/auth*`
flows; `platforms.tsv` platform plugins and gateway adapters;
`gateway_routes.tsv` aiohttp/FastAPI routes; `rpc_methods.tsv` `@method(...)`
in `tui_gateway`; `plugins.tsv` every bundled `plugin.yaml`.

## Work queue (dependency order)

Derived from the TSVs (row counts in parentheses). Each tier unblocks the next;
items within a tier are independent. Crate names are from the Redesign table.

### Tier 0: structure (unblocks everything)
1. `contracts`/`config`: DONE for structure: credentials, profile selection and the profile config/SOUL helpers live in `hermes-config`; `config::schema::Config` types every `config_keys.tsv` key (3 non-key rows stay none). Config gaps (#224), dotenv layering (#221), managed scope, secret refs and terminal env bridges are ported. Remaining: rewire remaining per-feature coercing parsers to read from `Config`, and port behavior for schema-only `partial` rows (streaming/browser/most display/agent timeout keys).
2. `tools`: `Tool` trait + registry (schema, toolset, capability check, effect class) is extracted (`crates/tools/src/registry.rs`); 19 tools and 11 core toolsets are registered, with dispatch/MCP/plugin seams. Remaining: broad unported tools/toolsets (vision/media/browser/computer/kanban/connectors) and upstream platform distributions.
3. `providers`: profile data, catalogs, capability/context tables, request policy/quirks, request trace, credential pools, Codex/Nous/Anthropic OAuth and prompt-cache lifecycle are ported (partial). Remaining: dynamic provider plugins, Bedrock/Azure/Vertex adapters, live catalogs, fallback chains and other OAuth flows.
4. `exec`: **Extracted** as `crates/exec` (`hermes-exec`) with `ExecBackend` trait, `BackendRegistry`, local + Docker + local PTY backends, the background process registry, output capture and `execute_code` local kernel. Remaining: SSH/Modal/Daytona/Vercel sandbox backends, persistent shell snapshots, process checkpoints/notifications.
5. `platforms`: `Platform` trait and delivery contract live in `hermes-gateway`, with Telegram, Discord and Slack implementing the trait (bounded), an API-server trait shim, registry/settings/router integration, media policy/cache and chunker. Outbound delivery routing records obligations but live non-local senders are disabled. Remaining platforms/routes stay `none`/`partial`.

### `config`
6. Config writer + `hermes config` subcommand (unblocks `/config`, `/reload`, setup, many slash rows).
7. Secret sources, vault, redaction expansion; `HERMES_*` state-dir/managed-dir consumers (3 env rows currently read-only).
8. Remaining `config_keys` sections: terminal.*, streaming, browser, stt, telemetry (11 demoted rows).

### `providers`
9. Provider plugin data/catalogs/quirks/capabilities: partial-DONE for the chat-completions-compatible hosts, profile data, catalogs, capability/context tables and request policy; dynamic plugins/live catalogs remain.
10. Credential pools + fallback chains (`agent_init_fallback`), `hermes fallback`: partial (pools/OAuth; fallback execution chains open).
11. Auth flows: partial (Nous device flow/refresh, Anthropic PKCE, Codex device/PKCE, credential pools and `hermes auth` commands); remaining xAI/Qwen/MiniMax/Z.ai-OpenRouter flows, env seeding, leases and shared store open.
12. Model picker + catalogs + capability/context-length tables: partial (offline catalog/capability/context tables done; interactive `hermes model` picker and live `/v1/models` open).
13. Bedrock and Azure Foundry adapters: open.
14. Auxiliary client: partial (compression/background-review caller, OAuth/pool routing, key_cmd, TLS, extra_body, inherit_from; other aux tasks and fallback/health/watchdog open).

### `tools`
15. `clarify` (partial: CLI stdin prompt), `session_search` (DONE: FTS5/scroll/read/lineage/browse), `vision_analyze`/`video_analyze` (open, aux needed).
16. MCP client: partial (stdio/HTTP/SSE client, tools list/call, OAuth token refresh, CLI add/test/configure, schema/collision/trust); interactive OAuth/DCR, sampling/elicitation, other MCP surfaces and supervision open.
17. `cronjob_manage`: DONE for tool/journal over jobs.json; daemon execution/delivery partial (live sender gap).
18. `execute_code` (DONE bounded local kernel/tool RPC; remote backends/AST guard open), `delegate_task` (DONE bounded synchronous runtime; background/live controls open).
19. `image_generate`, `video_generate`, `text_to_speech`, transcription (need provider registry).
20. Browser stack (`browser_cdp`, `browser_dialog`, `browser_exec`, `browser_vault`), then `computer_use`.
21. Kanban tools (need kanban store in `sqlite`), `message_agent`/platform tools (need `platforms`).

### `agent` (runtime)
22. Provider fallback integration, empty-response/truncation/repetition ladders completion.
23. Subagents (`agent/subagents`): partial (synchronous runtime + delegate_task); checkpoints maintenance CLI and session rewind/undo partial; `/branch` and full rollback open.
24. Busy/queue/steer/goal semantics (`/queue`, `/steer`, `/stop`, `/goal`, `/bg`, `/btw`): partial (gateway router/busy modes; broad slash/goals open).
25. Account usage/billing views (`/usage` full, `/billing`, `hermes usage`): partial (usage/insights slices).
26. Monitoring, completion notices, verify, LSP diagnostics: partial (LSP diagnostics, verify/doctor live probes, session refresh prompts; OTLP/monitoring/browser live probe open).

### `sqlite`
27. Session retention, lineage adoption, rescue, storage limits (`hermes sessions` 22 rows, `/branch`, `/autoprune`).
28. Gateway stores (response store, run store, delivery ledger tables, cron execution/claims,
    hosted-room reservations).
    Status: partial-DONE: response store, durable run idempotency/events, delivery ledger
    (`SqliteDeliveryLedger`), cron executions/claims, session resources and hosted-room
    reservations exist in `crates/sqlite`; live sender/queue handoff and remaining authority
    tables remain open.

### `scheduler`
29. Scheduler daemon, delivery, quota/unreachable ladders, jobs with scripts/skills/toolsets (`hermes cron` 15 rows): partial-DONE via opt-in daemon + execution ledger + `deliver_cron` ledger integration (`docs/cron-scheduler.md`); live platform sender bridge, delivery_queue handoff, monitor/context archives and cron providers remain open.

### `gateway` and `platforms`
30. Inbound router, session keys, authz/pairing, busy/queue: partial (steer, other slash commands, resets, owner notices open).
31. Delivery ledger, chunking, media fetch/cache: partial-DONE (owner liveness/claims/redelivery, chunker, media policy/cache; live senders/mirror/API media routes open).
32. API server remainder: sessions/jobs/capabilities/responses/profile prefix/cron fire/room grants/dashboard routes are ported (58 `gateway_routes.tsv` partial rows); PTY/WS dashboard, some session/chat/Responses gaps and most web_routers remain open.
33. Transports via the trait: Telegram, Discord and Slack are partial (core + extensions; gaps in docs/parity/PLATFORM_EXTENSIONS_GAPS.md); whatsapp, signal, matrix, email, sms etc remain open.
34. Webhooks ingress, MS Graph, remaining platforms: open.

### `rpc`, clients, `plugins`
35. `tui_gateway` JSON-RPC over stdio/WS: partial (`crates/rpc` 13 implemented TSV methods/inline extras of 148; replay/transport/turn loop; ~131 methods, server->client requests, auth/tickets and multi-profile gaps in `crates/rpc/GAPS.md`).
36. ACP adapter (`hermes acp`): open.
37. Plugin host + manifest + external worker: partial (bounded host/worker/tool policy/hooks; in-process/entry-point plugins, full protocol, install/catalog CLI and hook wiring open; 102 plugin rows still none).
38. `cli` subcommand backlog: largely ported for config, status, doctor, logs, dump, completion, backup/restore, hooks, tools, memory, uninstall, update, verify, security audit, MCP add/test/configure; remaining gaps per TSV notes.
39. `tui` client and `web` dashboard: partial (`crates/tui`, dashboard API/embedded UI); desktop shell and PTY/console/WS remain open.
40. Ops: partial (backup/restore, uninstall safety slice, update verification/apply, verify, security audit); installer/service management, packaging, evals, batch runner and trajectory compressor remain open.

## Structural problems found

1. **No inventory-driven spec.** Items were added as the turn loop grew, so
   absent subsystems never surfaced. Fix: this file plus the generated
   inventory (above); `--check` keeps it in sync with the pinned tree.
2. **Everything lives in the `cli` binary crate** (44k of 57k lines): provider
   adapters, tools, gateway, cron, review. Gateway, TUI gateway, ACP, desktop
   and platforms cannot reuse them, contrary to `architecture.md`.
3. **No registries.** Upstream is registry-driven: tools register with schema,
   toolset and capability check; providers are plugins with catalogs and
   quirks; platforms implement one adapter contract. The port hard-codes a
   `Toolset` enum, three `ApiMode`s and one HTTP server, so each new upstream
   item means editing central matches instead of adding a module.
4. **No platform/delivery abstraction.** The gateway is an OpenAI-compatible
   server, while upstream's gateway is an inbound/outbound message router with
   sessions, auth, delivery ledgers and 22 transports.

## Redesign

Split the workspace to match upstream ownership before adding breadth:

| Crate | Owns | Moves from |
| --- | --- | --- |
| `contracts` | messages, tool calls, events, IDs, errors | (grow) |
| `config` | config schema, precedence, profiles, credentials/.env | `cli/credentials`, `profiles` |
| `sqlite` / `store` | all persistence repositories | (grow) |
| `providers` | `Provider` trait, wire adapters, provider registry with catalogs/quirks, auth flows, pools, fallback | `cli/model*`, `providers`, `auxiliary` |
| `tools` | `Tool` trait + registry (schema, toolset, capability check, effect class), all tools | `cli/tools`, tool modules |
| `exec` | terminal backends (local, docker, ssh, modal, …), process registry | `cli/terminal` |
| `agent` (runtime) | turn loop, compaction, truncation/empty/repetition ladders, aux tasks, review, subagents | `runtime` + `cli` pieces |
| `gateway` | router, sessions, authz/pairing, delivery ledger, API server | `cli/gateway*` |
| `platforms` | `Platform` trait + one module per transport | new |
| `scheduler` | cron daemon and delivery | `cli/cron*` |
| `rpc` | tui_gateway JSON-RPC (stdio/WS), ACP | new |
| `plugins` | plugin host, manifest, external Python worker | new |
| `cli` | argument parsing, REPL rendering, subcommands only | — |
| `tui`, `web`, `desktop` | clients (Ratatui, Dioxus, Tauri) | new |

## Plan

1. **Inventory as data.** Generate `PORT_SPEC/inventory/*.tsv` from the pinned
   tree: every tool name, toolset, CLI subcommand, slash command, config key
   (`cli-config.yaml.example`), provider plugin, platform plugin, gateway route,
   RPC method and env var. Each row links to a checklist item and parity entry.
   A CI test fails when a row has no status. This makes "missing" visible.
2. **Restructure** into the crates above with no behavior change (pure moves,
   tests stay green), introducing the `Tool`, `Provider` and `Platform`
   registries.
3. **Breadth by registry**, prioritized by dependency: tool registry parity →
   provider registry + auth flows → aux client → gateway router/delivery +
   platforms → tui_gateway RPC + TUI → plugins → dashboard/desktop → ops.
4. Keep the rolling 3-agent pipeline, but each agent takes rows from the
   inventory, not free-form TODO picks.
