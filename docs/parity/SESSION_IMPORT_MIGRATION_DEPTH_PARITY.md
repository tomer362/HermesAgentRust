# Session import and profile/config migration depth

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`.
This slice deepens the Python snapshot importer and profile/configuration state migration.

## Session import (`crates/sqlite/src/session_import.rs`)

The importer was split out of `crates/sqlite/src/lib.rs` into its own module; `lib.rs` keeps the
destination schema and re-exports the public import API unchanged.

### Multimodal content

- Sentinel-encoded structured content (`\0json:[...]` / `\0json:{...}`) is now rendered into the
  Rust store's text transcript instead of refused:
  - `text` / `input_text` / `output_text` blocks keep their text, joined with newlines;
  - image (`image`, `image_url`, `input_image`, `image_ref`, `screenshot`) → `[image]`;
  - audio (`audio`, `input_audio`) → `[audio]`;
  - document (`document`, `input_file`, `file`, `pdf`) → `[document]`;
  - other typed blocks → `[<type>]`;
  - `_multimodal` tool-result envelopes keep a non-empty `text_summary`, otherwise join text parts
    or render `[multimodal tool result]`;
  - literal placeholder strings (`[image]`, `[audio]`, `[document]`, …) pass through unchanged.
- A malformed reserved-prefix string still fails closed as a literal string, matching Python's
  `_decode_content`; valid JSON strings remain decoded as before.

### Remaining message sidecars/columns

Destination `messages` columns added (validated on read before any write):
`effect_disposition`, `platform_message_id`, `observed`, `_compressed_summary`, `compacted`,
`api_content`, `display_kind`, `display_metadata`, `display_identity` (BLOB), `display_order`,
`message_uid`, `absorbed_message_uids` (JSON array), `tool_call_uids` (JSON), `tool_call_uid`.
Absent source columns or NULL values stay NULL in older destination tables (altered in place inside
the import transaction). The source `active` column is read alongside the payload (NULL/0 rows are
the rewound rows Python hides; any non-0/1 value rejects the whole import before any destination
write) and `parent_session_id` is trimmed, with empty/whitespace parents stored as NULL.

### Foreign coding-agent session import (`foreign_sessions.rs`, `sessions_import.rs`)

- Source spellings fold through `normalize_source` (`claude`/`codex`, whitespace, case, `@` prefix);
  CLI path inference folds Windows separators before matching `.claude` / `.codex` / `rollout-*.jsonl`,
  and explicit paths must be regular files.
- Discovery does not descend directory symlinks (escapes/loops can no longer traverse outside the
  root) while symlinked files are still canonicalized and kept only when resolved inside the root;
  directory walks and equal-mtime ordering are deterministic.
- Claude/Codex parsing matches Python truthiness for `isSidechain`/`isMeta` and falls back to
  `[ran tool: tool]` for an empty tool name.
- Browser import disambiguates a taken profile title with upstream's ` (<last 12 chars of id>)` suffix
  instead of dropping the title on the unique-title constraint.

### Metadata references and usage tables

- Source `sessions.system_prompt_hash` is preserved in `session_metadata.system_prompt_hash`.
- When a source `system_prompts` table exists, the referenced prompt resolves into
  `session_metadata.system_prompt` (for `stored_system_prompt` / resumed turns), and a `tool_names`
  SHA-256 reference resolves to its JSON `tools[]` pin (for `stored_tool_pin`).
- Source `session_model_usage` rows for selected sessions are validated and copied into the
  destination breakdown table; a session with aggregate counters and no per-route rows is seeded
  with one usage row matching the store's one-time usage seed. Malformed counts/costs reject the
  whole import before any destination write.

### Atomic batch lineage

- Multi-session imports still commit one transaction with deterministic lock ordering and exact
  IDs. Parent edges are checked in selection order: an edge that would close a cycle is detached
  (mirroring upstream `_attach_import_parents`), while a dangling parent outside the batch is kept
  for Python lineage fidelity. A defensive post-insert pass clears any remaining cycle.

### Bedrock issuer stamps

- `crates/providers/src/model/reasoning_replay.rs` honors a Bedrock
  `bedrock.native_assistant` issuer record on the Anthropic Messages replay path: a non-Claude
  issuer drops the turn's thinking blocks (an unresolved application-profile ARN is treated as
  unknown, not foreign), matching upstream `reasoning_minted_outside_claude`. The ordered
  `anthropic_content_blocks` sidecar keeps its stored order.
- `crates/cli/tests/import_reasoning_replay.rs` resumes an imported snapshot against a loopback
  Bedrock Converse endpoint and verifies a foreign-stamped GPT turn loses its sealed reasoning
  while a Claude-stamped turn keeps its signed thinking.

## Profile and configuration state migration

### Profile config migration (`crates/cli/src/config_cmd.rs`, `crates/config/src/profile_*.rs`)

- `hermes config migrate` gained a silent non-interactive path
  (`migrate_profile_config_if_outdated`) installed through a `hermes-config` hook.
- A `--clone` / `--clone-from` profile migrates an outdated copied `config.yaml` before publish;
  `--clone-all` snapshots remain byte-for-byte apart from runtime/history stripping.
- `hermes profile import` migrates an outdated imported config before publication.

### Profile identity migration (`crates/sqlite/src/profile_identity.rs`)

- `hermes profile rename` (and the dashboard rename route) rewrites:
  - `session_metadata.profile_name`, `agent:<old>:` session-key prefixes, and
    `origin_json.profile`;
  - `delivery_ledger.adapter_profile` / `session_key`, `gateway_admissions.session_key` and routing
    receipts in root `state_meta`;
  - Kanban `tasks.assignee`, `task_runs.profile` and `kanban_notify_subs.notifier_profile` in
    `kanban.db` and `kanban/boards/*/kanban.db`.
- `hermes profile migrate-identity <old> <new>` retries the migration (idempotent). Profile delete
  purges root delivery/admission/routing identity (`purge_profile_identity`) without deleting
  session history.

### Migration state commands

- `hermes migrate relay [--all-profiles] [--no-validate]` (`crates/cli/src/migrate_relay.rs`)
  converts legacy `HERMES_NEMO_RELAY_ATIF_*` / `ATOF_*` variables into a Relay observability
  `relay-plugins.toml`, comments the legacy `.env` lines out, and sets
  `HERMES_NEMO_RELAY_PLUGINS_TOML`. `hermes update` runs the same best-effort hook for every
  profile home.
- Profile clone `--sync-imports` carries `import-sync.json` (the agent-importers sync manifest);
  `--sync-imports` without a clone source is refused with upstream wording.

### Profile transfer compatibility

- Named-profile exports now also drop exact `gateway-connections.json`,
  `gateway-connection-tokens.json` and `backend_migration.json` stores (as well as their copies).
- Default-profile export allow-list includes `kanban.db`, `kanban/` and `import-sync.json` in
  addition to the existing cron/memories/plugins/skills/scripts/session surfaces, so profile
  transfer carries board and sync state.
- Cron jobs, memories, memory-provider config, plugins and Kanban databases travel with the profile
  directory on clone/rename/export/import; runtime trees stay excluded/cleaned as before.
- Import staging uses a read-only-safe cleanup guard (owner-write bits are restored without
  following symlinks before removal), runs a final resolved-path containment pass over every
  archive symlink after all links exist, and aligns upstream's name-inference / multi-root error
  wording. A process-wide publish lock serializes create/import publication so a racing name is
  refused with the standard exists error instead of interleaving staging.

## Tests added / updated

- `crates/sqlite/tests/session_import.rs`: multimodal content + placeholders rendering and stored
  round-trip; existing import tests preserved.
- `crates/sqlite/tests/session_import_depth.rs`: remaining sidecar columns and malformed-value
  rejection; malformed/inactive `active` values; whitespace/self/through-destination parent cycle
  edges; `system_prompts` prompt/tool-pin resolution; `session_model_usage` copy + aggregate
  seed + analytics; malformed usage rejection; atomic batch cycle-edge break with dangling parent
  preserved; batch validation rollback.
- `crates/sqlite/src/foreign_sessions.rs` unit tests: source spelling normalization, truthy
  sidechain/meta skipping, empty tool-name fallback, directory-symlink discovery refusal, browser
  duplicate-title suffix.
- `crates/cli/tests/sessions_import.rs`: Codex directory-path refusal and Windows/cross-platform
  `infer_source` unit coverage.
- `crates/sqlite/tests/profile_identity_rekey.rs`: session/delivery/admission/state_meta/Kanban
  rekey, underscore literal matching, purge behavior.
- `crates/providers/src/model/reasoning_replay.rs`: foreign/own/legacy/ARN Bedrock issuer tests.
- `crates/cli/tests/import_reasoning_replay.rs`: imported Bedrock issuer resume test.
- `crates/cli/tests/migrate_relay_cli.rs`: single/profile-all Relay migration, TOML shape, env
  selection, idempotent skip.
- `crates/cli/tests/profile_state_migration_cli.rs`: rename identity migration + retry command,
  clone vs clone-all config migration, import config migration and credential-store exclusion,
  `--sync-imports`.
- `tests/compare_session_import.py`: multimodal session now imports and projects `[image]`.

## Known gaps

- Multimodal content is flattened to text placeholders; structured part lists are not replayed as
  multimodal wire content on resumed sessions.
- `session_model_usage` rows are copied/seeded, but `session_admissions`/`worker_executions` runtime
  history tables are not imported.
- Bedrock issuer policy is applied to Anthropic Messages and Converse replay; live provider switch
  learning/rejected-signature suppression is unchanged.
- Profile config migration relies on the CLI-installed hook; library-only callers that bypass the
  `hermes` binary (e.g. dashboard unit tests constructing `Profiles` directly) do not auto-migrate
  until the hook is installed by a host process.
- Profile clone channel stripping/`--clone-channels`, MCP seeding, `--keep-skills` pruning,
  hub-skill installer seam, wrapper alias lifecycle and `hermes migrate <agent>` agent importers
  are covered in
  [`PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md`](PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md) and
  [`PROFILE_CONFIG_DEPTH_PARITY.md`](PROFILE_CONFIG_DEPTH_PARITY.md); dynamic plugin channel
  inventory hooks, live multiplexer control-socket hot-serve notifications and library-only
  config migration hook installation remain unported. Relay TOML validation through `nemo_relay`
  is skipped because the Python package is not a Rust dependency.
