# RPC remaining methods — slice 3 parity notes

Upstream reference: pinned `tui_gateway/` at `403e2102` (`methods_session.py`,
`methods_session_control.py`, `methods_config.py`, `methods_profiles.py`,
`methods_tools.py`, `methods_images.py`, `methods_free_tier.py`,
`methods_shared_metrics.py`, `methods_slash.py`, `methods_complete.py`,
`contracts/canonical*.py`, `contracts/sessions.py`, `contracts/config_free_tier_control.py`,
`contracts/profiles_vault_complete_foreign_subagents.py`, `contracts/tools_commands.py`,
`contracts/tools_mcp_plugins.py`, `contracts/billing_delegation_pets.py`,
`contracts/tools_commands.py`) plus `gateway/session_stored_reads.py`,
`gateway/session_tui_ops.py`, `gateway/session_tui_reads.py`,
`gateway/session_viewer_automation.py`, `gateway/session_reactions.py`,
`gateway/session_handoff.py`, `gateway/session_prune.py`, `gateway/handoff_target.py`,
`gateway/session_commands.py`, `gateway/session_clarify*`, `gateway/session_usage.py`,
`agent/oneshot.py`, `agent/terminal_image.py`, `gateway/session_local_inventory.py` and
`agent/battery.py`.

This slice adds 52 contract-listed RPC methods (262 of 294 total contract names now
implemented; 32 remain) while preserving existing wire envelopes, error codes, replay and
server-request behavior. External services (free-tier portal, diagnostics upload, shared
metrics sink, image generation, CLI runner, side agent, battery, delegation registry) are
injectable seams with fail-closed/no-network defaults.

## Implemented methods

- **Canonical session extras** (`crates/rpc/src/session_ops.rs`,
  `crates/rpc/src/session_export.rs`, shared `crates/tools/src/session_export.rs`):
  `session.info`, `session.transcript`, `session.context_breakdown`, `session.account_usage`,
  `session.export`, `session.save`, `session.prune`, `session.detach`,
  `session.automation`, `terminal.resize`, `rollback.session_diff`, `clarify.respond`,
  `command.observe`.
  - `session_export.rs` uses the shared snapshot/renderer extracted from CLI `/save`
    (`hermes_tools::session_export`) so CLI and RPC produce identical JSON/Markdown/HTML
    bytes with redaction and a 16 MiB cap; `session.save` writes atomically without clobber
    under `<profile>/sessions/saved/hermes_conversation_*.json`.
  - `session.transcript` reads stored active rows over the compression lineage with
    `limit` 1..500, oldest/latest paging, order-bound opaque cursor, 2 MiB page shaping and
    subagent child lookup (live registry then persisted status records).
  - `session.automation` runs persisted `GoalManager`/`LoopManager`/`HeartbeatManager`
    calls and returns `{state, value, error?}` with upstream `__state__`/`__gate__` wiring;
    unknown calls refuse as canonical `invalid_params`.
  - `session.detach` matches the live per-connection subscription token; stale/foreign
    tokens answer `detached: false`. `LiveState` now tracks per-peer subscription ids and
    exposes `subscription_id` in create/resume snapshots.
  - `session.prune` maps supported `DashboardPruneQuery` filters and deletes
    `never_active_days` empty sessions; `rollback.session_diff` bounds the diff body.
- **Activity** (`crates/rpc/src/reactions.rs`, `insights.rs`): `message.react`,
  `insights.get` over SQLite reactions/insights.
- **Profiles** (`crates/rpc/src/profiles_admin.rs`): `profiles.create`,
  `profiles.describe`, `profiles.configure`, `profiles.get_asset`, `profiles.set_asset`,
  plus `profiles.list` now projects `ui_meta`, `_ui_meta_revisions` and `has_avatar`.
  `ui_meta` writes use a per-profile lock, 64 KiB cap and per-key CAS revisions persisted in
  `profile.yaml`; MCP toggles copy missing servers from the launch profile's raw config so
  `${VAR}` references stay intact; assets accept PNG/JPEG/WebP data URLs/base64 (2 MB cap).
- **Tools/config/CLI** (`crates/rpc/src/tools_ops.rs`, `cli_ops.rs`, `side_agent.rs`,
  `shell.rs`, `backend.rs`): `tools.show`, `tools.configure`, `reload.env`, `reload.mcp`,
  `llm.oneshot`, `cli.exec`, `agents.list`. New `TurnRunner::process_summary` is
  implemented by `ProfileBackend`; `llm.oneshot` uses the injected `SideAgentRunner` or
  default `AuxiliaryTaskClient`; `cli.exec` uses `CliExecutor` (local scrubbed process
  runner by default); `command.observe` fires `pre_command` with upstream `surface/platform`
  `cli` payloads.
- **Free tier / shared metrics** (`crates/rpc/src/free_tier.rs`, `shared_metrics.rs`):
  `free_tier.status/provision/ack_notice/claim_nudge/challenge_result` (plus local
  `billing.state` override when a guest trial carries inference) and all 11
  `shared_metrics.*` methods with raw `telemetry.shared_metrics` consent, `OFFER_VERSION=2`,
  opt-out receipt purge, onboarding latches and desktop daily/long-frame day latches.
- **Host / diagnostics** (`crates/rpc/src/host.rs`, `diagnostics.rs`): `system.battery`
  (`BatteryBackend`, local pmset/sysfs probe) and `diagnostics.share_nous`
  (`DiagnosticsBackend`, force-redacted bundle).
- **Delegation / handoff** (`crates/rpc/src/delegation_handoff.rs`,
  `crates/sqlite/src/lib.rs`, `crates/runtime/src/subagent/background.rs`):
  `delegation.status`, `delegation.pause`, `handoff.request`, `handoff.state`,
  `handoff.fail`. Durable handoff fields (`handoff_state/platform/error`) live in
  `session_metadata`; `request_session_handoff`/`session_handoff_state`/
  `fail_session_handoff` are new SQLite helpers. `BackgroundSubagentRegistry` gained
  `list_active_snapshot()`.
- **Image** (`crates/rpc/src/image.rs`): `image.generate` (`ImageBackend` wrapping
  `hermes_tools::image_generate::ImageGenerate`) and `image.render` (unicode half-block
  cells or kitty virtual placements honoring `display.inline_images`).

## Shared changes

- `protocol.rs`: canonical refusal helper (`REFUSAL_CODE=4001`, `refusal`,
  `refusal_detail`).
- `server.rs`: new injectable seam fields/builders (`with_free_tier_backend`,
  `with_shared_metrics_backend`, `with_diagnostics_backend`, `with_image_backend`,
  `with_cli_executor`, `with_battery_backend`), per-profile write lock, env snapshot cache,
  per-session column width and subscription ids, one-line dispatch arms and contract key
  sets.
- `server_requests.rs`: `resolve_clarify` settles an open clarify request from
  `clarify.respond`.
- `host.rs`: `BatteryReading`/`BatteryBackend`/`system_battery`, public profile-root helpers.
- `crates/tools/src/session_export.rs`: snapshot/render logic moved from CLI
  `save_transcript.rs` (CLI still owns explicit destination/usage handling).
- `crates/sqlite/src/session_dashboard.rs`: prune query accepts last-active bounds,
  archived/include-pinned filters.
- `crates/rpc/src/files.rs`: atomic profile-state file helpers (internal).
- `crates/rpc/src/lib.rs`: module declarations and public seam exports.
- No `PORT_SPEC` edits.

## Verification

- `crates/rpc/tests/slice3_local_stores.rs`: canonical session reads/transcript/export/save/
  detach/prune, automation + command.observe, profiles/assets/tools config/reload.env/
  reload.mcp/agents.list, reactions/insights/delegation/handoff.
- `crates/rpc/tests/slice3_runtime_seams.rs`: clarify.respond round-trip, llm.oneshot/
  cli.exec/battery/diagnostics seams, image generate/render, free-tier provisioning/notice/
  offer/challenge/billing override, shared-metrics consent/events/latches/opt-out,
  agents.list process summary.
- Existing `hermes-rpc` test suite stays green.

## Known bounded gaps

See `crates/rpc/GAPS.md` ("Slice 3 bounded implementation notes" and "Unported upstream
methods") for detailed gaps. Highlights: no real network/portal MCP reload or image URL
download, no compaction handoff rows/durable cursor state in `session.transcript`, no
`evaluate_after_turn`/`command` automation calls (fail closed), no handoff watcher execution,
`delegation.pause` flag not yet consulted by spawn admission, `profiles.configure` model
guard not ported, `llm.oneshot` temperature/max_tokens not forwarded, `reload.env` does not
mutate process env, image render PNG/BMP only, and prompt admission controls remain unported
to preserve `prompt.submit`'s exact `{"status":"streaming"}` response.
