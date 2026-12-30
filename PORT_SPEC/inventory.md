# Upstream inventory and coverage audit

Reconciled audit of the pinned upstream (`403e21026342e4fb5856fee10926213e10b9e678`)
against `dev/port` at `5b80529` (#352), with the post-#352 reconciliation through
`e79e830` (#385) recorded in `parity.md` and `TODO.md`, incorporating the merged feature
commits that landed after `6acfe13` (#238) plus the earlier reconciliation. The TSV row
statuses below retain the #352 baseline except where explicitly re-tallied; per-feature
parity docs and `parity.md` carry the newer evidence. The checklist in
[TODO.md](TODO.md) records the work queue; [parity.md](parity.md) records behavioral
evidence and per-feature gap references under `docs/parity/`. Every row still has to reach
"done" (or an explicit human scope decision) with parity evidence before the port is
complete. Bounded rows remain `partial` with their gaps in notes and in the parity ledger.

## Machine-checked inventory caveats

The TSVs below are generated from the pinned upstream by `scripts/inventory/generate.py`
(stdlib only; parses with `ast`/text, never executes upstream code), then reconciled by hand.
The generator extracts static registrations only. In particular:

- **RPC inventory is partial**: the generator emits 148 static `@method(...)` rows, while the
  pinned `tui_gateway/` handlers plus contract declarations expose 294 method names (dynamic
  decorators such as `@_session_method`, `@_correction_method`, `@_room_method`, contract
  `method(...)`/`canonical_method(...)` declarations and bot-relay loops). All `294` upstream
  contract-listed RPC names are implemented as of #385 (#356/#371/#376/#385); bounded
  behavioral gaps are recorded in `crates/rpc/GAPS.md`.
- **Dashboard auth and some routers are missing from the generator**: routes in
  `hermes_cli/dashboard_auth/routes.py` and `hermes_cli/memory_oauth.py` are not visited by
  `gen_routes`; the reconciled TSV adds the 11 auth routes and 2 memory-OAuth routes that are
  ported. Routes in Rust-only extensions (`/api/vault/*`, `/api/skills/trust`, `/api/skills/taps`,
  `/api/logs/files`, `/api/insights`, `/api/security/status`, browser/CUA admin endpoints) are
  not upstream inventory rows.
- **Dynamic CLI/RPC rows**: agent-importer subcommands (`migrate openclaw|claude-code|codex|cursor|
  grok-bot|openbot`), `peer dm|run|status|stop`, Rust-extension `mcp logout`, `sessions refresh-prompts` vs generator artifact
  `refresh-prompts`, and Rust-only `kanban`/cron claim/outcome/resolve rows were added by hand.
  `generate.py --check` exits 0 for missing ids in this revision, but reports stale warnings for
  these hand-added/dynamic rows and for a few upstream variables the generator no longer sees
  (`ANTHROPIC_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `HERMES_MEDIA_*`); do not run the generator
  destructively without re-reconciling those notes.
- `plugins.tsv` remains `none` for all 102 bundled Python plugin manifests because the port has
  no in-process Python plugin runtime; native equivalents are tracked in `platforms.tsv`,
  `providers.tsv` and `tools.tsv` instead.
- Tools count as `partial`/`done` only with a "reachable from: ..." note naming the sessions
  that offer them; `crates/contracts/tests/inventory.rs` enforces this and the TSV shape.

## Scale

| | Upstream | Rust port |
| --- | --- | --- |
| Python (non-test) | ~1.20M lines | — |
| TypeScript clients (`ui-tui`, `web`, `apps/shared`, installer) | ~226k lines (+ desktop) | 0 |
| Rust | — | ~647k src + ~128k tests (775k total, 1,105 `.rs` files, 270 integration test files) |
| Model-facing tools | ~63 inventory rows (~45 registered upstream + dynamic) | 62 registry entries/toolset entries (48 partial, 1 done, 8 gap, 6 none) plus runtime MCP/plugin tools |
| CLI subcommands (`hermes_cli/subcommands`) | 338 TSV rows (incl. dynamic/hand-written/Rust-extension rows) | 226 partial, 46 done, 66 none |
| Slash commands | ~95 / 106 TSV rows | 55 partial, 51 none (CLI/gateway/RPC/TUI ported subsets) |
| Messaging platforms | 22 + API server + webhooks | 15 partial (API server, webhook, Telegram, Discord, Slack, WhatsApp Cloud, Signal, Matrix, Mattermost, Teams, Email, SMS, IRC, Google Chat, ntfy), 9 none |
| Model provider plugins | 38 plugin dirs / 44 profiles + 21 auth-flow rows | 97 partial rows, 6 none; 3 wire adapters + native Bedrock/Gemini/Vertex/Azure, OAuth/device/PKCE flows, custom providers |
| RPC methods | 294 contract/handler names across `tui_gateway` (148 static rows in TSV) | 294/294 upstream contract-listed names implemented (#385) + port extensions; behavioral gaps in `crates/rpc/GAPS.md` |
| Dashboard routes | 399 TSV rows after adding missed auth/memory-OAuth routes | 172 baseline partial; additional admin/remaining-router slices merged (#354/#363/#373/#383) not yet re-tallied in TSV |

## Coverage by subsystem

Status: **none** (no code, no checklist item), **gap** (checklist exists but little code or
no production reachability), **partial**, **done**.

### Agent core (`run_agent.py`, `agent/`, ~180k)

| Area | Upstream | Status |
| --- | --- | --- |
| Turn loop, durability, tool batches | `conversation_loop`, `turn_*` | partial (durable turns/tool batches/interrupted unknown-effect recovery; production effect reconciliation open) |
| Context compaction | `context_compressor*` (290k file) | partial (lean/legacy/micro/native strategies, handoff/prune, tool stubs/dedup/images/archive pointers; caveats in docs/parity/COMPACTION_STRATEGY_PARITY.md) |
| Truncation, repetition, empty-response ladders | `turn_truncation`, `turn_empty_response`, `repetition_guard` | partial (shared runtime reliability module #277; legacy host call sites/fallback provider/reasoning-off gaps per AGENT_RELIABILITY_PARITY.md) |
| Auxiliary client (all aux tasks, fallback, health, rate-limit backoff, structured output, stream watchdog) | `auxiliary_client.py` + 20 modules | partial (production `AuxiliaryTaskClient` with route resolver, main fallback, retry/backoff, OAuth/pool, key_cmd/TLS/extra_body/inherit_from, max_tokens; callers compression/background review/vision/goal judge/curator/MCP sampling; other tasks and gaps in docs/parity/AUX_GOAL_DRIVERS_PARITY.md) |
| Provider fallback chains and credential pools | `agent_init_fallback`, pools | partial (pools/OAuth/fallback CLI/aux fallback chain; full main-route fallback chain, discovery and env/singleton seeding open) |
| Account usage, billing views, Nous account usage | `account_usage*`, `billing_*` | partial (usage windows/cache warming, pricing/actual cost/aux usage, insights; portal billing/step-up/guest reports open) |
| Subagents / `delegate_task` | `agent/subagents/` (9.4k), `plugins/delegation` | partial (joined synchronous runtime + background registry/live list/steer/stop/continue, durable status, RPC/CLI; gateway HTTP joined; resume/stall/plugin gaps in SUBAGENT_DELEGATION_PARITY.md) |
| Checkpoints and `/rollback` | `agent/checkpoints/` | partial (git-backed manager, pre-tool/turn hooks, `/rollback`, undo hints, prune/clear; gaps in CHECKPOINTS_ROLLBACK_PARITY.md) |
| LSP diagnostics | `agent/lsp/` | partial (stdio client/service/lint tiers; managed Node install tiers open; fake-server tested) |
| Secret sources, vault backends, redaction | `secret_sources/`, `vault_backends/`, `redaction/` | partial (local ChaCha20 vault + items/keychain seam, Bitwarden/1Password/command sources, scoped exact-value registry, expanded redaction/security posture; Fernet incompatibility, interactive prompts/PM install, some regex edges and prompt-vs-deny gaps per SECRETS_VAULT_PARITY.md and SECURITY_REDACTION_PARITY.md) |
| Proxy sources | `proxy_sources/` | none (platform proxy env bootstrap and egress status only; proxy_sources registry unported) |
| Prompt cache lifecycle | `prompt_cache_lifecycle/` | partial (host clock/route recording/SQLite persistence/timer scheduling wired #272; replay transport unavailable, per-session host cache/start_in_flight gaps) |
| Monitoring, completion notices, verify | `monitoring/`, `completion_notices/`, `verify/` | partial (OTLP HTTP JSON exporter, gateway monitoring/log wiring, service management/supervision, completion notice renderer/lifecycle, process notices, verification evidence ledger; SDK protocol/periodic export/idle wake/durable delegation notices open) |
| Coding context, context breakdown | `coding_context`, `context_breakdown` | partial (`/context`, runtime reliability context estimates; provider prompt anchors not persisted) |
| Pet | `agent/pet/` | none |
| Background review | `background_review.py` | partial (interactive/gateway review, staged writes, fork accounting, lifecycle hooks, external memory mirroring; memory read-before-write, max-input/extra-tools, curator refine/nudges gaps) |
| ACP client and OpenAI bridge | `acp_client`, `acp_openai_bridge` | partial (ACP server core/stdio/gateway WS relay #285/#304, client/provider/bridge seams; full gateway RPC projection, editor MCP spawn, subprocess facade lifecycle gaps in ACP_SERVER_PARITY.md) |

### Providers and auth (`plugins/model-providers`, `hermes_cli/auth*`, ~600k)

| Area | Status |
| --- | --- |
| Chat Completions, Anthropic Messages, Responses wires | partial (all three adapters, streaming/tools/usage/cache/reasoning; remaining request-policy caveats in docs/parity/MODEL_CATALOG_DEPTH_PARITY.md and parity.md) |
| Native Bedrock, Gemini/Vertex, Azure Foundry adapters | partial (#245; advanced credential/identity/reasoning/cache/schema gaps in NATIVE_PROVIDER_ADAPTERS_PARITY.md) |
| Codex runtime + OAuth (`codex_runtime`, `auth_codex*`) | partial (device-code + fixed loopback PKCE OAuth, CLI import/self-heal, stored-token routing, Responses request policy/issuer/retry ladder; app-server runtime/quota probes/open) |
| Nous portal auth (device flow, refresh), credential pools, `hermes auth` | partial (device flow, shared store/singleton, pools, auth subcommands, Anthropic/Codex/xAI/Qwen/MiniMax/OpenRouter OAuth, cross-profile imports; cross-process locks/leases/fork heal/guest billing/other providers open) |
| Anon auth, OAuth grants store, PKCE plugin | partial (Anthropic/Codex PKCE internal; oauth grant store/merge used by restore/clone; anon guest mint/handoff and plugin PKCE open) |
| xAI, Qwen OAuth, MiniMax, Z.ai/Kimi, OpenRouter auth flows | partial (xAI/Qwen/MiniMax/OpenRouter in `hermes auth`; Z.ai/Kimi endpoint probing open) |
| 38 provider plugin dirs / 44 profile rows and their model catalogs, quirks and capability flags | partial (profile data/catalogs/capability/context tables, DeepSeek/LM Studio/TokenHub/profile quirks, live models.dev/pricing/catalog caches and SWR refresh, usage warming; native Python plugin callbacks/runtime, router disk mirror/org policy, provider default_max_tokens/fixed_temperature open) |
| Model picker, model catalogs, capability/context-length tables | partial (offline catalogs/tables, interactive `hermes model`/MoA/fallback pickers, cached/live catalogs and pricing; remaining picker menu/OAuth/Portal/live probe gaps in INTERACTIVE_PICKERS_PARITY.md and MODEL_CATALOG_DEPTH_PARITY.md) |

### Tools (`tools/`, plugins, ~83k)

| Area | Status |
| --- | --- |
| read_file, write_file, patch (V4A), search_files, terminal, process, todo, memory, skills_*, web_* | partial–done (document toolchain incl. PDF/legacy Office, all web backends with DNS pinning, Docker/PTY/SSH, LSP lint integration; session_search done) |
| clarify | partial (schema/validation/result JSON + CLI stdin, RPC server-request and gateway/TUI transports with timeouts/partial answers; remaining authority/owner-routing/config gaps) |
| execute_code (code kernel, RPC, remote kernel) | partial (local persistent Python kernel + tool RPC + project/strict env scrub, remote `SandboxRunner` seam, lifecycle/AST guard, stale warnings, cancellation, Windows watchdog; real remote SDK adapters/host wiring gaps in EXECUTE_CODE_SANDBOX_DEPTH_PARITY.md) |
| delegate_task | partial (joined + background registry live controls/status/RPC; gateway joined; resumable/stall/plugin gaps in SUBAGENT_DELEGATION_PARITY.md) |
| session_search | done (FTS5 discovery/hydration, scroll/read/search-in-session/browse/lineage) |
| cronjob_manage | partial (full tool surface + daemon/tick/detached drain worker/ticker/delivery ledger/scripts/skills; remaining gaps in CRON_DAEMON_DELIVERY_PARITY.md) |
| lsp_diagnostics | partial (stdio LSP service/tool and lint tiers; managed install tiers open; generator row still absent) |
| send/react/message tools (`message_agent`, `react_to_message`) | partial (reachable in gateway/messaging Bot Chat turns with platform messenger or durable reaction store; local peer/relay receipts/cancel; live target-profile authority/bot chain/desktop relay gaps) |
| vision_analyze, video_analyze | partial (native wire shapes, transcode/validation, max_tokens; gaps in MEDIA_SPEECH_PARITY.md) |
| image_generate (9 backends), video_generate (4) | partial (provider registry/backends; gaps in MEDIA_SPEECH_PARITY.md) |
| text_to_speech, transcription (`speech/`) | partial (Edge CLI seam/provider registry; local Python runtimes/packing/whisper gaps) |
| browser (CDP, browser-use, browserbase, firecrawl, vault, dialog) | partial (#249/#315; launcher/cloud/safety seams, vault item/autofill depth; gaps in BROWSER_COMPUTER_USE_PARITY.md) |
| computer_use (cua) | partial (#249/#315; cua-driver status/transport/permissions seams; install/doctor/grant/native daemon gaps) |
| kanban tools | partial (16 tools + dispatcher/notifier/goal gate/artifacts/scratch; no production goal judge, worktree workspaces, supervision gaps in KANBAN_DISPATCHER_JUDGE_PARITY.md) |
| MCP client (discovery, OAuth, elicitation, tool agent) | partial (stdio + Streamable HTTP + SSE, tools list/call, interactive OAuth/DCR/PKCE + flow sessions/quarantine, sampling + URL/standard elicitation, resources/prompts/utility, lazy schema cache/startup, supervisor/cooldown, lifecycle RPCs and dashboard OAuth callbacks; gaps in MCP_INTERACTIVE_PARITY_NOTES.md) |
| auxiliary tools (`x_search`, desktop UI, project, catalog, connections, onboarding) | partial (x_search/project/catalog/connections/setup_beat ported with explicit opt-in; desktop UI tools remain gap because no production DesktopBackend; remote catalog/hosted connector/portal gaps in AUXILIARY_TOOLS_PARITY.md) |
| deferral, arg coercion/validation, fuzzy match, file read tracking, write guards | partial (approval shell parser/guards, deferral/search schema validation, fuzzy suggestions, workspace read tracking; remaining edge cases in GOALS_TOOL_COERCION_PARITY.md) |
| Tool registry, toolsets, toolset distributions, capability checks | partial (registry/Tool trait + 30 toolsets including browser/cua/kanban/messaging/media/auxiliary; platform restrictions, enabled gating and post-setup hooks; upstream platform distributions/bundles/plugin toolsets partial) |

### Terminal backends (`terminal_backends/`, ~18k)

Local, Docker, local PTY, SSH (control-dir/session reuse/options/remote-home/scp/tar sync), shell state/secret handoff, durable session cwd, remote profile sync, process registry with notifications/watch/heartbeat/persist_on_release/output logs/receipts/`processes.json` recovery, and the verification evidence ledger are ported behind the `hermes-exec` `ExecBackend` contract (`crates/exec`). Modal/Daytona/Vercel ship injectable requirement/config/snapshot/sync seams but no vendor SDK/CLI adapters; non-Unix PTY, auto shell-init consumption, remote worker output-log adoption, sudo askpass, hosted-scope visibility and Windows multiplex behavior remain **gap/none**. Tests use fake CLI/Unix surfaces rather than live daemons/remote hosts.

### Persistence (`persistence/`, `hermes_state*`, `sqlite_support`, ~110k)

Session store, approvals/permanent grants, import (WAL/sidecars/multimodal flattened/state columns/usage/admissions refs), response store, run idempotency/events, delivery ledger, cron claims/executions/incidents, session resources, hosted-room reservations, kanban/worktree/reactions/verification evidence: partial. Session authority/workers, housekeeping, retention (`session_retention`), rescue, lineage adoption, storage limits and user copy modules remain **none/partial** (CLI archive/prune/repair/export/import slices exist; full upstream modules do not).

### Gateway (`gateway/`, ~150k) and platforms (`plugins/platforms`)

| Area | Status |
| --- | --- |
| OpenAI-compatible API server: chat, sessions, jobs, capabilities, responses, idempotency, tools | partial (sessions/jobs/capabilities/responses/room grants/chat stream/durable runs ported; remaining gaps in crates/gateway/DASHBOARD_PARITY.md) |
| API server runs, response store, profile prefix, cron routes, memory sessions, room dispatch | partial (durable run events/retention/cap, response store, profile prefix, cron jobs/fire JWT, room grants, memory session cache; full hosted-room driver/log, ES JWT algorithms and session authority open) |
| Inbound router, busy/queue (interrupt, queue, steer), session keys and routes, `/new` | partial (slash commands, reply/media context, idle/daily reset policy, `sessions.json` migration, durable admission FIFO, bot loop guard, home-channel owner notices, approval/clarify live waiters; remaining slash commands/platform media/approval parity gaps in PLATFORM_MESSAGING_PARITY_NOTES.md) |
| Goals, auto-resume, heartbeat, idle exit, restart, drain, housekeeping (`run*.py`) | partial (gateway continuity/drain/steer recovery #267, goal/loop/heartbeat drivers in CLI/RPC, gateway cron ticker; full upstream gateway run loops/restart/housekeeping/auto-resume remain open) |
| Authorization (allowlists), DM pairing | partial (pairing store/CLI, allowlists, pair/ignore/decline, bot-loop guard; cross-process lock/legacy migration/allowlist mirroring/WhatsApp aliases open) |
| Owner identity, approval actor, access policy | partial (shared approval authority/live waiters/cards #288, clarify live bridge; approval_actor admin/approvers_only/session authority gaps in GATEWAY_APPROVAL_PARITY.md) |
| Delivery, delivery ledger, outbound, mirror, response filters, chunking, media fetch/policy/cache | partial (ledger liveness/claims/redelivery, chunker, outbound webhooks and mirroring, media DNS pinning/transcode/Docker paths, queue handoff drain worker; live senders for standalone daemon/settlement edge cases open) |
| Platforms: telegram | partial (polling + webhook/watchdog/albums/media/format/interactions; gaps) |
| Platforms: discord, slack | partial (core + media/streaming/interactions/reactions/recovery/forum/voice/aws/workspaces/audio/model-picker; gaps in docs/parity/PLATFORM_EXTENSIONS_GAPS.md) |
| Platforms: whatsapp cloud, signal, matrix, mattermost, teams, email, sms, irc, google_chat, ntfy | partial (tested against fakes/loopback; per-adapter gaps in docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md and WEBHOOK_EMAIL_SMS_PARITY_NOTES.md) |
| Platforms: whatsapp (bridge), line, simplex, bluebubbles, buzz, photon, raft, a2a | none |
| Webhooks (ingress, coalesce, filters, MCP events) | partial (signatures/filters/coalescer/route scripts/cron triggers/outbound/mirroring/dashboard subscription admin; durable admission/receipt/multiplex gaps in WEBHOOK_EMAIL_SMS_PARITY_NOTES.md) |
| MS Graph webhook | none |
| Hosted rooms (~40 modules), kanban watchers, relay, control socket | partial (room-member grants/reservations/run scope/RoomLink controls/ACP relay/driver discussion; full hosted-room service worker/lease keeper, replication, peer run HTTP dispatch and live approval waiter open) |
| Bot loop guard, bot chain, peer notices | partial (bot loop guard, rosters/local receipts/relay/peer DM, reactions; bot-to-bot chain/hop guard and async peer run control/open) |

### Scheduling (`cron/`, ~23k)

Listing, schedule math, tick, `cronjob_manage`, execution ledger, explicit opt-in daemon,
detached delivery drain worker, gateway multi-profile ticker/queue-only drain, delivery
integration, incident alerting/warning suppression/agent.log, quota/unreachable ladders,
scripts/toolsets/no_agent/skills, archive retention and managed-store script bootstrap:
partial (`docs/cron-scheduler.md`, `docs/parity/CRON_DAEMON_DELIVERY_PARITY.md`). Live
standalone platform sender bridge, delivery_queue settlement edge cases, monitor/context_from
model pins, MCP toolset merge in one-shot paths, cron providers (Chronos API) and cron
provider registry remain open.

### CLI (`hermes_cli/`, ~350k, `cli.py`)

Ported subcommands (partial unless noted in TSV): chat, transcript, compaction, import/restore,
import-session(s), sessions, approvals, profile (incl. export/import/migrate-identity/soul),
gateway (run/start/restart/stop/status/install/uninstall/setup), cron (incl. opt-in daemon,
drain-worker, scripts, incidents), mcp (add/list/remove/test/configure/login/reauth/logout/
presets/catalog/install), skills (trust/untrust, tap, list/inspect/search/install/uninstall/
check/update/audit/list-modified/diff/reset/repair-official/opt-in/opt-out), curator, pairing,
auth (pools/OAuth), config, status, doctor, debug, dump, logs, memory (incl. setup), completion,
backup, import, restore, uninstall, update, verify, security audit, hooks, webhook, bundles,
checkpoints, clipboard, fallback, moa, model, setup (partial), usage, insights, skin, migrate
(agent importers, relay, xai), plugins (install/update/update-all/search/browse/doctor/validate/
adopt/trust-update-url/pack/catalog/check-updates/list/show/enable/disable/config/capabilities/
auto-update/idle-tasks/remove), acp, kanban, peer (add/list/remove/dm; run/status/stop parity
errors), worktree (list/audit only), secrets/vault (local vault + Bitwarden/1Password/command
sources), browser (connect/disconnect/status), computer-use (status/permissions status).
**None/unported or explicit parity-error stubs**: connectors (hosted client), browser
close-profile/export-signins, computer-use install/doctor/permissions grant, codex-runtime,
console, dashboard/serve/login UI CLI, desktop/gui, egress management, journey/learning,
peer async run/status/stop, pets, proxy commands, rename/browse legacy, setup tts/gateway
sections, slack/webapp/whatsapp CLI, worktree prune/restore, profile install/update,
skills browse/config/publish/snapshot, plugins runtime in-process Python/dependency install.

Classic CLI rendering (banner, status bar, modal, footer, render, process dock, inline images,
skins, i18n/locales): **none** (plain line REPL).

### Clients and protocols

| Area | Status |
| --- | --- |
| `tui_gateway` JSON-RPC over stdio/WebSocket (~52k) | partial (`crates/rpc`: transport/envelope/replay/server requests/branch/config/subagent/bot-relay/MCP/vault/groups methods + profile backend; 104 upstream names implemented; 190 contract-listed methods open in `crates/rpc/GAPS.md`) |
| `ui-tui` terminal client (~127k TS) | partial (`crates/tui`: rich markdown/themes/picker/search/clipboard/paste/editor/queue/subagent/todo chrome + reconnect; gaps in `crates/tui/GAPS.md`) |
| `web` dashboard + PTY (~71k TS), `hermes_cli/web_routers` | partial (dashboard auth/OIDC/native PKCE/WS tickets/WS chat/pub-events/PTY/console/ACPRelay, config/env/model/provider/memory/skills/tools/plugins/profiles/sessions/ops/logs/insights/git/webhooks/vault routes; remaining routers and SPA gaps in DASHBOARD_PARITY.md and DASHBOARD_PTY_RELAY_PARITY.md) |
| `apps/desktop`, `apps/shared` | none |
| ACP adapter (`acp_adapter/`, `hermes-acp`) | partial (stdio server core, session/prompt streaming, permissions quorum, model/config options, FS capability, gateway `/api/acp` WS relay; gaps in ACP_SERVER_PARITY.md) |

### Extensions and operations

Bounded plugin host/manifest/external Python worker, plugin lifecycle/hooks/shell hooks,
plugin install/update/catalog/pack/doctor/validate CLI, skills hub remote adapters/curator
guards/scanner/ledger/external roots, memory providers, security/vault/redaction, backup/
restore, uninstall cleanup, update verification/hooks, project verify + evidence ledger,
security audit, gateway service management/supervision/OTLP tracing and packaging depth are
partial (see `crates/tools/src/plugins/GAPS.md`, `docs/parity/PLUGINS_CLI_PARITY.md`,
`docs/parity/SKILLS_REMOTE_PROJECT_PARITY.md`, `docs/parity/SECURITY_REDACTION_PARITY.md`,
`docs/parity/PACKAGING_OPERATIONS_PARITY.md`, `docs/parity/AGENT_OBSERVABILITY_PARITY.md`).
In-process Python plugins, Python dependency admission/PM, dynamic plugin loaders/object
providers, context-engine/config-backend/delegation plugin protocols, installer/launch
scripts, release tooling, docs/website, evals/batch runner/trajectory compressor, WSL/Termux
packaging, Windows GUI UAC and macOS Arm64 release verification remain **none/partial**.

## Machine-checked inventory

The inventory is data in [`inventory/*.tsv`](inventory/), generated from the
pinned upstream by `scripts/inventory/generate.py` and reconciled by hand. Columns:
`id`, `kind`, `upstream_source`, `status`, `port_ref`, `notes`. Status is one of
`done`, `partial`, `gap`, `none`, `out_of_scope`; `port_ref` is a Rust path or
TODO item and must be set for `done`. `done` means the bounded Rust contract is tested
(`session_search`, `ping`, `session.events.{since,stats}`, and exact CLI subcommands);
`partial` means tested code exists with explicit gaps in notes/ledger; `gap` includes code
no session can use yet; `none` means no behavior yet. Nothing is `out_of_scope`; scope
decisions belong to humans. A tool counts as `partial` or `done` only with a
"reachable from: ..." note naming the sessions that offer it; the inventory test enforces it.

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
status, unique ids, `done` rows have a `port_ref`) without the upstream checkout.

Reconciled counts at `5b80529`:

| File | Rows | done | partial | gap | none | out_of_scope |
| --- | --- | --- | --- | --- | --- | --- |
| `cli_subcommands.tsv` | 338 | 46 | 226 | 0 | 66 | 0 |
| `config_keys.tsv` | 227 | 0 | 224 | 0 | 3 | 0 |
| `env_vars.tsv` | 626 | 0 | 267 | 0 | 359 | 0 |
| `gateway_routes.tsv` | 399 | 0 | 172 | 0 | 227 | 0 |
| `platforms.tsv` | 24 | 0 | 15 | 0 | 9 | 0 |
| `plugins.tsv` | 102 | 0 | 0 | 0 | 102 | 0 |
| `providers.tsv` | 103 | 0 | 97 | 0 | 6 | 0 |
| `rpc_methods.tsv` | 148 | 3 | 49 | 0 | 96 | 0 |
| `slash_commands.tsv` | 106 | 0 | 55 | 0 | 51 | 0 |
| `tools.tsv` | 63 | 1 | 48 | 8 | 6 | 0 |
| `toolsets.tsv` | 681 | 1 | 75 | 1 | 604 | 0 |

The 3 `config_keys` none rows are commented/non-key example lines (`agent.compression`,
`agent.interrupt`, `unchanged`). `gateway_routes.tsv` includes 11 dashboard-auth and 2
memory-OAuth rows missed by the generator; 227 upstream routes remain none (largest groups:
files 21, local_models 18, ops 17, dashboard_ui 16, status 14, cron 13, messaging 13, git 12,
audio 10, skills 9, mcp 8, profiles 8, gateway_connections(+reach) 14, tools 7, webapp/
webapp_access 10). `toolsets.tsv` includes 7 Rust split/extension rows (browser-cdp,
browser-use, messaging, stt and their memberships) plus parent rows for platform bundles
that resolve to ported default subsets; upstream membership rows remain `none` where the
full bundle is not implemented.

Row kinds: `tools.tsv` registry registrations, schema dicts and tools named by
toolsets (kanban and `message_agent` register dynamically); `toolsets.tsv`
toolsets, `toolset-tool:`/`toolset-include:` membership and batch
distributions; `cli_subcommands.tsv` nested parsers and aliases;
`slash_commands.tsv` `CommandDef` entries and aliases; `config_keys.tsv`
uncommented and commented-example keys of `cli-config.yaml.example`;
`env_vars.tsv` names read via `os.environ`/`getenv`/`get_env_value` plus
`.env.example`; `providers.tsv` provider plugins, profiles and `hermes_cli/auth*`
flows; `platforms.tsv` platform plugins and gateway adapters;
`gateway_routes.tsv` aiohttp/FastAPI routes; `rpc_methods.tsv` static `@method(...)`
in `tui_gateway`; `plugins.tsv` every bundled `plugin.yaml`.

## Remaining in-scope gaps (ordered audit at `403e2102` vs `5b80529`)

1. **Release verification and live environments**: macOS Arm64 release build/tests (still
   open in TODO), Linux/Windows CI runtime depth, live Docker/SSH/cloud-sandbox/daemon/
   messaging-platform credentials, and the differential harness failures observed below
   (the repo's `tests/compare_*.py` scripts need a provisioned upstream Python 3.14
   environment; with an isolated temp venv 15/27 pass and 12 fail or need updated fixtures/
   expectations — see parity.md "Differential harness verification").
2. **RPC / client protocol**: 190 contract-listed upstream `tui_gateway` methods remain
   unregistered, grouped in `crates/rpc/GAPS.md` as billing/subscription/free-tier/usage
   (17), connectors (12), display/pets/system/i18n/shared-metrics (41), attachments/media/
   input/voice/wake (20), browser/shell/CLI/process/runtime (14), sessions/prompts/handoff/
   projects/onboarding/automation (69), profiles/plugins/groups-replication/model/workers
   (17). Also remaining TUI gaps (`crates/tui/GAPS.md`) and ACP projection/client gaps
   (`docs/parity/ACP_SERVER_PARITY.md`).
3. **Dashboard routers**: 227 upstream routes remain unported across files/uploads (21),
   local_models (18), ops (credentials/pairing/hooks/backup 17), dashboard_ui (16), status/
   curator/learning/portal/cloud (14), cron UI (13), messaging onboarding/relay (17),
   git mutating/gh/auth (12), audio/voice (10), skills hub REST (9), MCP non-OAuth server/
   catalog CRUD (8), profile session/tree/setup-command (8), gateway-connections(+reach 14),
   actions/backend-migration/transfer (14), tools model/config/post-setup (7), webapp/
   webapp_access (10), delegation/desktop_plugins/shared_metrics/ui_preferences/uploads/
   display (19). See `crates/gateway/DASHBOARD_PARITY.md`.
4. **Gateway and platforms**: WhatsApp bridge, LINE, SIMPLEX, BlueBubbles, Buzz, Photon,
   Raft, A2A, MS Graph unported; hosted-room service worker/lease keeper/replication/peer
   HTTP dispatch; standalone daemon live sender bridge/delivery_queue settlement; durable
   webhook admission/multiplex profile routing; bot-chain loop/per-event cooldown, desktop
   peer relay, async peer run control; approval durable queue/coalescing/approval_actor
   admin; platform adapter gaps per `PLATFORM_EXTENSIONS_GAPS.md`,
   `PLATFORM_MESSAGING_PARITY_NOTES.md`, `WEBHOOK_EMAIL_SMS_PARITY_NOTES.md`.
5. **Agent and providers**: remaining auxiliary tasks/fallback/health/structured-output
   rungs and gateway pollers; provider native adapter credential/identity/request-policy
   gaps; Codex app-server runtime; dynamic Python provider/plugin callbacks; router disk
   mirror/org policy; provider default_max_tokens/fixed_temperature; prompt-cache host
   replay transport/route persistence; remaining compaction/reliability host call sites.
6. **Tools, terminal, MCP, plugins and skills**: MCP dashboard non-OAuth server/catalog
   routes, host interactive cards/retry/Webhook delivery/wire subscription utilities;
   plugin in-process Python/dependency admission/PM/object-provider protocol/OS isolation;
   skill publish/snapshot/config/browse and some hub adapter caches/concurrency; terminal
   Modal/Daytona/Vercel real SDK adapters/sudo askpass/non-Unix PTY/auto-shell-init; desktop
   `DesktopBackend` host and `read_terminal`/`close_terminal`/`xai_video_edit`/`xai_video_extend`;
   browser launcher/cloud/real-profile/CUA daemon gaps; media/speech managed gateways and
   local runtimes; kanban production goal judge/worktree/supervision.
7. **Operations, security and migration**: credential mirroring/auth sharing and hub-skill
   installs; live restore coordination/`--keep-host` and OS service/GUI uninstall cleanup;
   release/git/fleet update protocol/signatures; vault Fernet interop/keychain profile
   custody/interactive prompts/trusted CDP fill; secret source PM installs/encrypted cache;
   startup posture automatic logging; profile description auto/credential mirroring;
   installer/launch/release/docs/evals/batch/trajectory compressor.
8. **Inventory/tooling**: improve `scripts/inventory/generate.py` extraction for dynamic RPC
   decorators/contracts, dashboard_auth/memory_oauth routers and dynamic CLI registrations;
   the pinned `403e2102` convention remains authoritative until then.

## Structural problems found (historical; status at `5b80529`)

1. **Inventory-driven spec** — fixed: inventory TSVs + this audit + parity ledger now drive
   the work queue; generator gaps above remain.
2. **Everything in the `cli` binary crate** — largely fixed: code is split into
   `contracts`, `config`, `sqlite`, `providers`, `tools`, `exec`, `runtime`, `gateway`,
   `rpc`, `tui`, `acp`, `cli` crates aligned with `architecture.md`.
3. **No registries** — largely fixed for tools/providers/platforms/toolsets/plugins (registry
   tables and traits exist); some central enums (e.g. `ApiMode`) still remain.
4. **No platform/delivery abstraction** — mostly fixed: `Platform` trait, registry,
   router, delivery ledger, chunker, media layer and plugin platform hooks exist; live
   sender/bridge and hosted-room remainder are gaps above.

## Redesign

Split the workspace to match upstream ownership before adding breadth:

| Crate | Owns | Moves from |
| --- | --- | --- |
| `contracts` | messages, tool calls, events, IDs, errors | (grow) |
| `config` | config schema, precedence, profiles, credentials/.env, vault/secrets | `cli/credentials`, `profiles` |
| `sqlite` / `store` | all persistence repositories | (grow) |
| `providers` | `Provider` trait, wire adapters, native adapters, provider registry, auth flows, pools, fallback | `cli/model*`, `providers`, `auxiliary` |
| `tools` | `Tool` trait + registry, all tools, MCP/plugin/skills | `cli/tools`, tool modules |
| `exec` | terminal backends (local, docker, pty, ssh, modal, daytona, vercel), process registry | `cli/terminal` |
| `runtime` | turn loop, compaction, truncation/empty/repetition ladders, aux tasks, review, subagents, goals/loops | `runtime` + `cli` pieces |
| `gateway` | router, sessions, authz/pairing, delivery ledger, API server, dashboard | `cli/gateway*` |
| `platforms` | `Platform` trait + one module per transport | new |
| `scheduler` | cron daemon and delivery | `cli/cron*` |
| `rpc` | tui_gateway JSON-RPC (stdio/WS), hosted rooms | new |
| `acp` | ACP server/client seams and relay | new |
| `plugins` | plugin host, manifest, external Python worker (currently under `tools/src/plugins`) | new |
| `cli` | argument parsing, REPL rendering, subcommands only | — |
| `tui`, `web`, `desktop` | clients (Ratatui, dashboard, Tauri) | new |

## Plan

1. **Inventory as data** — done; keep it refreshed as above.
2. **Restructure** into the crates above — done for the main runtime; continue moving
   feature logic out of `cli`.
3. **Breadth by registry**, prioritized by dependency: tool registry parity → provider
   registry + auth flows → aux client → gateway router/delivery + platforms → tui_gateway
   RPC + TUI → dashboard/ACP → plugins → ops.
4. Keep the rolling agent pipeline, but each agent takes rows from the inventory, not
   free-form TODO picks.
