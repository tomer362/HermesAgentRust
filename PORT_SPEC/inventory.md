# Upstream inventory and coverage audit

Audit of the pinned upstream (`403e2102`) against `dev/port` at #173. The
checklist in [TODO.md](TODO.md) was grown feature by feature from the turn loop
outward. It was never reconciled against a full upstream inventory, so whole
subsystems have no checklist item at all. This file is that inventory. Every
row must reach "done" with parity evidence before the port is complete.

## Scale

| | Upstream | Rust port |
| --- | --- | --- |
| Python (non-test) | ~1.20M lines | — |
| TypeScript clients (`ui-tui`, `web`, `apps/shared`, installer) | ~226k lines (+ desktop) | 0 |
| Rust | — | ~57k src + ~21k tests |
| Model-facing tools | ~45 | 13 |
| CLI subcommands (`hermes_cli/subcommands`) | 55 | 12 |
| Slash commands | ~95 | ~25 ported |
| Messaging platforms | 22 + API server + webhooks | API server only |
| Model provider plugins | 37 + auth flows | 3 wire adapters, custom providers |

## Coverage by subsystem

Status: **none** (no code, no checklist item), **gap** (checklist exists but
little code), **partial**, **done**.

### Agent core (`run_agent.py`, `agent/`, ~180k)

| Area | Upstream | Status |
| --- | --- | --- |
| Turn loop, durability, tool batches | `conversation_loop`, `turn_*` | partial |
| Context compaction | `context_compressor*` (290k file) | partial |
| Truncation, repetition, empty-response ladders | `turn_truncation`, `turn_empty_response`, `repetition_guard` | partial |
| Auxiliary client (all aux tasks, fallback, health, rate-limit backoff, structured output, stream watchdog) | `auxiliary_client.py` (427k) + 20 modules | gap (compression only) |
| Provider fallback chains and credential pools | `agent_init_fallback`, pools | partial (pools) |
| Account usage, billing views, Nous account usage | `account_usage*`, `billing_*` | none |
| Subagents / `delegate_task` | `agent/subagents/` (9.4k), `plugins/delegation` | none |
| Checkpoints and `/rollback` | `agent/checkpoints/` | none |
| LSP diagnostics | `agent/lsp/` | none |
| Secret sources, vault backends, redaction | `secret_sources/`, `vault_backends/`, `redaction/` | partial (redaction only) |
| Proxy sources | `proxy_sources/` | none |
| Prompt cache lifecycle | `prompt_cache_lifecycle/` | partial |
| Monitoring, completion notices, verify | `monitoring/`, `completion_notices/`, `verify/` | none |
| Coding context, context breakdown | `coding_context`, `context_breakdown` | partial (`/context`) |
| Pet | `agent/pet/` | none |
| Background review | `background_review.py` | partial |
| ACP client and OpenAI bridge | `acp_client`, `acp_openai_bridge` | none |

### Providers and auth (`plugins/model-providers`, `hermes_cli/auth*`, ~600k)

| Area | Status |
| --- | --- |
| Chat Completions, Anthropic Messages, Responses wires | partial |
| Bedrock adapter (`bedrock_adapter.py` 94k) | none |
| Azure Foundry / Azure identity | none |
| Codex runtime + OAuth (`codex_runtime`, `auth_codex*`) | gap |
| Nous portal auth (device flow, refresh), credential pools, `hermes auth` | partial |
| Anon auth, OAuth grants store, PKCE plugin | none |
| xAI, Qwen OAuth, MiniMax, Z.ai/Kimi, OpenRouter auth flows | none |
| 37 provider plugins (deepseek, fireworks, google/vertex, huggingface, lmstudio, ollama-cloud, nvidia, together-style hosts, router, …) and their model catalogs, quirks and capability flags | none (custom providers only) |
| Model picker, model catalogs, capability/context-length tables | none |

### Tools (`tools/`, plugins, ~83k)

| Area | Status |
| --- | --- |
| read_file, write_file, patch (V4A), search_files, terminal, process, todo, memory, skills_*, web_* | partial–done |
| clarify | none |
| execute_code (code kernel, RPC, remote kernel) | none |
| delegate_task | none |
| session_search | none |
| cronjob_manage | none |
| send/react/message tools (`message_agent`, platform tools) | none |
| vision_analyze, video_analyze | none |
| image_generate (9 backends), video_generate (4) | none |
| text_to_speech, transcription (`speech/`) | none |
| browser (CDP, browser-use, browserbase, firecrawl, vault, dialog) | none |
| computer_use (cua) | none |
| kanban tools | none |
| MCP client (discovery, OAuth, elicitation, tool agent) | gap (list only) |
| deferral, arg coercion/validation, fuzzy match, file read tracking, write guards | partial |
| Tool registry, toolsets, toolset distributions, capability checks | partial (hard-coded enum) |

### Terminal backends (`terminal_backends/`, ~18k)

Local only, behind the `hermes-exec` `ExecBackend` trait (`crates/exec`). Docker (egress, ownership), SSH, Modal, managed Modal, Daytona,
Vercel sandbox, sudo/askpass, file sync, process-registry checkpoints and WSL:
**none**.

### Persistence (`persistence/`, `hermes_state*`, `sqlite_support`, ~110k)

Session store, approvals, import: partial. Authority, gateway stores, workers,
housekeeping, retention (`session_retention`), rescue, lineage adoption,
storage limits and user copy: **none**.

### Gateway (`gateway/`, ~150k) and platforms (`plugins/platforms`)

| Area | Status |
| --- | --- |
| OpenAI-compatible API server: chat, sessions, idempotency, tools | partial |
| API server runs, response store, profile prefix, cron routes, memory sessions, room dispatch | none |
| Inbound router, busy/queue (interrupt, queue), session keys and routes, `/new` | partial |
| Goals, auto-resume, heartbeat, idle exit, restart, drain, housekeeping (`run*.py`, 1M+ chars) | none |
| Authorization (allowlists), DM pairing | partial |
| Owner identity, approval actor, access policy | none |
| Delivery, delivery ledger, outbound, mirror, response filters, chunking, media fetch/policy/cache | none |
| Platforms: telegram (text core) | partial |
| Platforms: discord, slack, whatsapp(+cloud), signal, matrix, mattermost, teams, google_chat, email, sms, irc, line, ntfy, simplex, bluebubbles, buzz, photon, raft, a2a | none |
| Webhooks (ingress, coalesce, filters, MCP events), MS Graph | none |
| Hosted rooms (~40 modules), kanban watchers, relay, control socket | none |
| Bot loop guard, bot chain, peer notices | none |

### Scheduling (`cron/`, ~23k)

Listing, schedule math, opt-in tick: partial. Scheduler daemon, delivery,
quota/unreachable ladders, scripts/skills/toolsets in jobs, cron providers
(chronos): **gap**.

### CLI (`hermes_cli/`, ~350k, `cli.py`)

Ported subcommands: chat, transcript, compaction, import, sessions, approvals,
profile, gateway, cron, mcp, skills, pairing, auth (pools). **None**: acp, login/logout, backup,
browser, bundles, checkpoints, clipboard, codex_runtime, completion,
computer_use, config, connectors, console, curator, dashboard, debug, doctor,
dump, egress, fallback, gui, hooks, insights, journey, logs, memory, migrate,
moa, model, monitoring, pause, peer, pets, plugins, prompt_size,
secrets, security, setup, skin, slack, status, tools, uninstall, update, usage,
vault, verify, webapp, webhook, whatsapp, worktree.

Classic CLI rendering (banner, status bar, modal, footer, render, process dock,
inline images, skins, i18n/locales): **none** (plain line REPL).

### Clients and protocols

| Area | Status |
| --- | --- |
| `tui_gateway` JSON-RPC over stdio/WebSocket (~52k) | none |
| `ui-tui` terminal client (~127k TS) | none |
| `web` dashboard + PTY (~71k TS), `hermes_cli/web_routers` | none |
| `apps/desktop`, `apps/shared` | none |
| ACP adapter (`acp_adapter/`, `hermes-acp`) | none |

### Extensions and operations

Plugin loader/API/manifest/catalog, memory-provider plugins, context-engine
plugins, config backends, dashboard auth, security-guidance, disk-cleanup,
achievements, skills hub/curator, optional skills/MCPs: **none**.
Install/update/repair/uninstall, bootstrap, launchers, startup watchdog,
logging (`hermes_logging`), backups, docker/nix packaging, evals, batch runner,
trajectory compressor: **none**.

## Machine-checked inventory

The inventory is data in [`inventory/*.tsv`](inventory/), generated from the
pinned upstream by `scripts/inventory/generate.py` (Python 3 stdlib only; it
parses with `ast`/text and never executes upstream code). Columns:
`id`, `kind`, `upstream_source`, `status`, `port_ref`, `notes`. Status is one of
`done`, `partial`, `gap`, `none`, `out_of_scope`; `port_ref` is a Rust path or
TODO item and must be set for `done`. Initial statuses come from inspecting
`crates/`: `done` only with tested Rust behavior (none yet), `partial` where
code exists, `none` otherwise. Name-matched `partial` env vars and config keys were verified against the Rust
code: pure name matches (OS vars, unread keys) were demoted to `none`; the rest stay
`partial` with a note of what is missing. No row is `done` yet (needs full upstream
behavior plus a named test). `none` rows in tools, slash commands, CLI subcommands
and providers carry the upstream module and the rows they depend on. Nothing is `out_of_scope`;
scope decisions belong to humans.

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
| `cli_subcommands.tsv` | 322 | 0 | 20 | 0 | 302 | 0 |
| `config_keys.tsv` | 227 | 0 | 224 | 0 | 3 | 0 |
| `env_vars.tsv` | 618 | 0 | 19 | 0 | 599 | 0 |
| `gateway_routes.tsv` | 386 | 0 | 12 | 0 | 374 | 0 |
| `platforms.tsv` | 24 | 0 | 1 | 0 | 23 | 0 |
| `plugins.tsv` | 102 | 0 | 0 | 0 | 102 | 0 |
| `providers.tsv` | 103 | 0 | 4 | 0 | 99 | 0 |
| `rpc_methods.tsv` | 148 | 0 | 0 | 0 | 148 | 0 |
| `slash_commands.tsv` | 106 | 0 | 21 | 0 | 85 | 0 |
| `tools.tsv` | 63 | 0 | 13 | 0 | 50 | 0 |
| `toolsets.tsv` | 674 | 0 | 19 | 0 | 655 | 0 |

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
1. `contracts`/`config`: DONE for structure: credentials, profile selection and the profile config/SOUL helpers live in `hermes-config`; `config::schema::Config` types every `config_keys.tsv` key (3 non-key rows stay none). Remaining: rewire the per-feature coercing parsers (`approval`, `memory`, `model`, `web`, `review`) to read from `Config`, and port behavior for the 200 schema-only `partial` rows.
2. `tools`: `Tool` trait + registry (schema, toolset, capability check, effect class) replacing the `Toolset` enum (unblocks 50 tool rows, 655 toolset rows).
3. `providers`: `Provider` trait + registry with catalogs/quirks/capability flags (unblocks 99 provider rows).
4. `exec`: terminal backend trait + process registry moved from `cli/terminal` (unblocks docker/ssh/modal rows, `execute_code`, `terminal.*` config). **Extracted** as `crates/exec` (`hermes-exec`): `ExecBackend` trait + `BackendRegistry` (`terminal.backend`, default `local`, unported names fail explicitly), `LocalBackend`, the background process registry and output capture. Remaining: the non-local backends themselves.
5. `platforms`: `Platform` trait and delivery contract (unblocks 23 platform rows, 374 gateway routes).
   Status: crate `hermes-gateway` (`crates/gateway`) now owns the API server (`api_server`), `Platform` trait, `PlatformRegistry` and delivery target/result/ledger record types; no transport implements the trait yet and outbound delivery is disabled, so the 23 platform rows and their routes stay `none`/`partial`.

### `config`
6. Config writer + `hermes config` subcommand (unblocks `/config`, `/reload`, setup, many slash rows).
7. Secret sources, vault, redaction expansion; `HERMES_*` state-dir/managed-dir consumers (3 env rows currently read-only).
8. Remaining `config_keys` sections: terminal.*, streaming, browser, stt, telemetry (11 demoted rows).

### `providers`
9. Provider plugin data for the chat-completions-compatible hosts (deepseek, fireworks, nvidia, together-style, lmstudio, ollama, huggingface, alibaba, zai, minimax, xiaomi ...; ~45 `provider-profile` rows).
10. Credential pools + fallback chains (`agent_init_fallback`), `hermes fallback`.
11. Auth flows: API-key store (`auth_store_*`, `auth_constants`), then device flow/PKCE/OAuth grants (`auth_device_flow`, `auth_oauth_*`), then codex, nous, qwen, xai, minimax, zai/kimi, openrouter. Partial: device flow, Nous login/refresh, credential pools and `hermes auth` pool commands.
12. Model picker + catalogs + capability/context-length tables (`hermes model`, `/model`).
13. Bedrock and Azure Foundry adapters.
14. Auxiliary client (all aux tasks, fallback, health, backoff) in `providers`, which unblocks vision, session_search summaries, video_analyze, STT.

### `tools`
15. `clarify` (needs agent interaction callback), `session_search` (sqlite FTS + aux), `vision_analyze`/`video_analyze` (aux).
16. MCP client: discovery, OAuth, elicitation (`hermes mcp`, 24 `plugins`/mcp rows).
17. `cronjob_manage` (needs `scheduler`).
18. `execute_code` (needs `exec`), `delegate_task` (needs agent subagents).
19. `image_generate`, `video_generate`, `text_to_speech`, transcription (need provider registry).
20. Browser stack (`browser_cdp`, `browser_dialog`, `browser_exec`, `browser_vault`), then `computer_use`.
21. Kanban tools (need kanban store in `sqlite`), `message_agent`/platform tools (need `platforms`).

### `agent` (runtime)
22. Provider fallback integration, empty-response/truncation/repetition ladders completion.
23. Subagents (`agent/subagents`), checkpoints and `/rollback`/`/rewind`/`/branch`.
24. Busy/queue/steer/goal semantics (`/queue`, `/steer`, `/stop`, `/goal`, `/bg`, `/btw`).
25. Account usage/billing views (`/usage` full, `/billing`, `hermes usage`).
26. Monitoring, completion notices, verify, LSP diagnostics.

### `sqlite`
27. Session retention, lineage adoption, rescue, storage limits (`hermes sessions` 22 rows, `/branch`, `/autoprune`).
28. Gateway stores (response store, run store, delivery ledger tables).
    Status: the run idempotency store and the durable delivery-obligation ledger
    (`SqliteDeliveryLedger`) exist in `crates/sqlite`; `DeliveryRouter::deliver_with` records
    each attempt in the ledger, while the response store remains open.

### `scheduler`
29. Scheduler daemon, delivery, quota/unreachable ladders, jobs with scripts/skills/toolsets (`hermes cron` 15 rows; blocked on `platforms` for delivery).

### `gateway` and `platforms`
30. Inbound router, session keys, authz/pairing, busy/queue: partial (steer, other slash commands, resets, owner notices open).
31. Delivery ledger, chunking, media fetch/cache.
32. API server remainder: runs store, profile prefix, cron routes (374 gateway routes; 12 partial).
33. First transports via the trait: telegram (text core done; formatting, media, streaming open), discord, slack, then whatsapp, signal, matrix, email, sms.
34. Webhooks ingress, MS Graph, remaining platforms.

### `rpc`, clients, `plugins`
35. `tui_gateway` JSON-RPC over stdio/WS (148 methods; unblocks `ui-tui`, desktop, dashboard).
36. ACP adapter (`hermes acp`).
37. Plugin host + manifest + external worker (102 plugin rows; unblocks memory/context-engine plugins, `hermes plugins` 31 rows).
38. `cli` subcommand backlog that only needs finished rows: config, status, doctor, logs, dump, completion, backup, hooks, tools, memory (each depends on items 1, 2, 6).
39. `tui` client (needs 35), then `web` dashboard/PTY and desktop.
40. Ops: installer/update/uninstall, packaging, evals, batch runner, trajectory compressor.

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
