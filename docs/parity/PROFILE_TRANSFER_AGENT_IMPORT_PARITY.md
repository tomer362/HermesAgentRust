# Profile clone/transfer seeding and agent import migration depth

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/profiles.py`, `profile_channels.py`, `profile_provision.py`,
`profile_model_seed.py`, `profiles_config.py`, `profiles_initialization.py`,
`profiles_export_scrub.py`, `home_data_layout.py`, `setup_agent_import.py`,
`migrate.py`, `setup_migration.py`, `subcommands/{profile,migrate}.py`,
`web_models.py`, `web_routers/{profiles,skills}.py`.
Read-only upstream docs: `website/docs/user-guide/import-from-other-agents.md`,
`website/docs/guides/migrate-from-openclaw.md`.

## Implemented

### Messaging-channel stripping (`--clone-channels`)

- `crates/config/src/profile_channels.rs` (bounded port of `hermes_cli/profile_channels.py`):
  - `ChannelKeyIndex` maps channel env keys to messaging platform ids using the canonical
    `<PLATFORM>_` prefixes, historical aliases (`EMAIL_`, `QQ_`, `GATEWAY_RELAY_`, `TWILIO_`),
    and gateway policy keys (`GATEWAY_ALLOW_ALL_USERS`, `GATEWAY_ALLOWED_USERS`). Shared tool
    prefixes (`EMAIL_`, `TWILIO_`, `HASS_`) are channel-owned only when the source explicitly
    enables that adapter or carries a complete credential set; policy markers are always
    channel-owned.
  - `strip_channel_env_file` removes channel assignments from `.env` while preserving comments,
    blank lines, `export ` prefixes and unrelated provider/tool keys verbatim.
  - `strip_channel_config` removes `platforms`, `gateway.platforms`, platform sections
    (top-level and under `gateway.`), and multiplexer-owner keys (`multiplex_profiles`,
    `profile_routes`) comment-preservingly, dropping an emptied `gateway:` section.
  - `strip_channel_settings` also drops per-bot runtime state (`platforms`, `pairing`,
    `whatsapp`, `gateway`, channel directories and `<platform>_*` entries) for `--clone-all`.
  - `channel_platforms_configured`, `shared_channel_credentials`,
    `format_stripped_notice`, `shared_credential_warning`, and `clone_channels_refusal` (when a
    live default multiplexer's `gateway_state.json` `served_profiles` owns the source) drive the
    CLI/dashboard notice and refusal.
- `crates/config/src/profile_create.rs` (`CreateOptions.{clone_channels,sync_imports,soul}`) strips
  channels for both config clones and `--clone-all` before publish unless `clone_channels` is set,
  refuses `--clone-channels` without a clone, and runs channel stripping before config migration.
- `crates/cli/src/profile_cmd.rs`, `crates/cli/src/main.rs`, and
  `crates/gateway/src/api_server/dashboard/profiles_admin.rs` expose `--clone-channels` / the
  dashboard `clone_channels` field and print/return the upstream-shaped notice or shared-credential
  warning.

### Skill/MCP seeding, model pinning and `--keep-skills`

- `crates/config/src/profile_provision.rs` (bounded port of `hermes_cli/profile_provision.py`):
  - `normalize_mcp_server_create` validates dashboard/CLI `MCPServerCreate` JSON shapes (exactly
    one of URL or command, transport-specific args/env rules, auth `none`/`header`/`oauth`) and
    builds the config entry; header auth stores `Authorization: Bearer ${MCP_<NAME>_API_KEY}` and
    keeps the secret out of `config.yaml`.
  - `write_profile_mcp_servers` skips malformed or caller-rejected entries, persists bearer tokens
    to the profile `.env` via the validated atomic env writer, and merges into `mcp_servers`
    comment-preservingly.
  - `write_profile_model` pins `model.provider` and `model.default` through the comment-preserving
    config editor.
  - `disable_unselected_skills` disables installed `SKILL.md` skills not listed in `keep_skills`
    (never `hermes-agent`), writing sorted `skills.disabled` idempotently.
  - `apply_provisioning` runs the steps best-effort after core create and returns structured
    results/warnings (`model_set`/`model_error`, `mcp_written`/`mcp_skipped`, `skills_disabled`).
- `crates/config/src/skills.rs` (`bundled_skills_dir`) shares the bundled-skill source lookup
  (`HERMES_BUNDLED_SKILLS`, then `skills/`) used by fresh-profile seeding (via
  `hermes_tools::skills_sync::sync_skills` in the CLI and dashboard routes) and existing
  `skills opt-out`/`skills install` commands.
- CLI `hermes profile create` (`crates/cli/src/main.rs`, `crates/cli/src/profile_cmd.rs`) adds
  `--clone-channels`, `--sync-imports`, `--model`, `--provider`, repeatable `--mcp-server`
  (JSON object or `@FILE`/JSON file), and repeatable/comma-separated `--keep-skills`; fresh
  profiles seed configured bundled skills and apply provisioning with provider validation and
  MCP security validation.
- Dashboard `POST /api/profiles` accepts `clone_channels`, `sync_imports`, `soul`, `model`, `provider`,
  `mcp_servers`, `keep_skills` and `hub_skills`; it validates provider names against the
  dashboard home's custom providers/built-in registry, validates MCP entries with the shared
  security validator, seeds bundled skills for fresh profiles when available, runs each hub
  identifier through the injectable `ProfileHubSkillInstaller` seam (default spawns detached
  `hermes -p <name> skills install <identifier> --yes`, returning `{identifier, pid}` entries and
  a warning when spawning fails), and returns
  `model_set`, `model_error`, `mcp_written`, `skills_disabled`, `hub_installs`, and `warnings`.
  `--clone-channels` refusal reads the live multiplexer served set through
  `crates/config/src/multiplexer_served.rs` (same live-pid guard as the dashboard/CLI).

### Launch credential mirroring (`--isolated-auth`, `--no-credentials`)

- `crates/config/src/profile_provision.rs` adds `mirror_launch_credentials`: a fresh profile copies
  the launch/profile `.env` only over the comment-only placeholder (never over a clone's own
  secrets; channel keys stripped unless `--clone-channels`), merges missing `stt`/`tts`/`voice`
  config sections comment-preservingly, and produces the `mirrored` receipt (`env`, tri-state
  `auth`, `model_inherited`, `voice`, warnings). `auth.json` is copied for `--isolated-auth` or a
  named/cloned source store, with cloned single-use OAuth grants stripped via the existing helper;
  a named source's subscription logins left in the root produce upstream's warning text. Shared
  root logins stay un-copied (the profile reads the root store).
- `CreateOptions` gained `launch_home`, `mirror_credentials` and `share_auth`;
  `create_with_report` feeds CLI output and the dashboard `mirrored` response. CLI
  `hermes profile create` exposes `--isolated-auth` / `--no-credentials` (refused with `--clone*`);
  dashboard `POST /api/profiles` accepts `mirror_credentials` / `share_auth`.

### Agent importer metadata depth

- Grok Bot scheduled routines now become paused cron jobs (or active with `--activate-routines`)
  with name, prompt, schedule (`cron`/`expr`/`interval`/`every`/`interval_minutes`), timezone and
  upstream paused reason; event routines are written to
  `grok-bot-import/<bot>-event-routines.md`. Unparseable routine schedules become warnings.
- OpenClaw imports read `exec-approvals.json` allowlist patterns, `messages.tts` / `talk.providers`
  / flat TTS mappings, template and `SecretRef {source: "env", id}` secrets, per-agent
  `agents/main/agent/auth-profiles.json` credentials, additional channel tokens (Discord, Slack
  bot/app, Matrix, Mattermost, MS Teams, Twitch, Nostr, BlueBubbles), TTS provider API keys
  (`ELEVENLABS_API_KEY` / `VOICE_TOOLS_OPENAI_KEY`), `tools.web.search.brave.apiKey` and
  `gateway.auth.token`; all secrets remain behind `--migrate-secrets` and file/exec SecretRefs
  warn instead of guessing.
- OpenClaw importer depth (same bounded local importer):
  - non-well-known `models.providers.*` entries with a `baseUrl` become `custom_providers` items
    (`name`, `base_url`, empty `api_key`, normalized `api_mode`: `anthropic`/`anthropic-messages`
    -> `anthropic_messages`, everything else -> `chat_completions`), conflict-skipped by name
    unless `--overwrite`; provider API keys resolve by provider name, base URL or API type;
  - messaging allowlists and platform fields import without `--migrate-secrets`: Telegram
    `credentials/telegram-default-allowFrom.json` plus channel `allowFrom`, Discord/Slack/
    WhatsApp/Signal/Matrix/Mattermost/MS Teams allowlists, Signal `account`/`httpUrl`, Matrix
    `homeserverUrl`/`userId`, Mattermost `url`/`teamId`, IRC server/nick/channels, Google Chat
    `serviceAccountKeyPath`, BlueBubbles server, Nostr relays, Twitch channels and Discord
    `requireMention`/`autoThread` config mappings (tokens/passwords/nsec stay gated); flat and
    `accounts.default` channel layouts both resolve;
  - workspace `tts/` assets copy non-destructively into `<profile>/tts/` skipping `.venv`,
    `generated` and `__pycache__`; conflicting files are kept unless `--overwrite`;
  - unmapped workspace docs (`IDENTITY.md`, `TOOLS.md`, `HEARTBEAT.md`, `BOOTSTRAP.md`) and
    config slices (`plugins`, `cron`, `hooks`, `memory`, `skills`, `ui`, `logging`/`diagnostics`,
    `agents.list`, `bindings`, model aliases, advanced `session`, non-secret channel extras with
    token/password/nsec keys omitted) are archived under
    `<profile>/migration/openclaw/<timestamp>/archive/`;
  - applying an OpenClaw import first writes a full pre-migration backup ZIP at
    `<profile>/backups/pre-migration-<timestamp>.zip` (same manifest format as `hermes backup`,
    restorable with `hermes import`; pruned to the last 5 same-prefix archives without touching
    other backups) unless `--no-backup` is passed; dry runs and profiles with no state skip it.

### Profile clone/import config migration consistency

- `crates/config/src/profile_config.rs` adds an injectable profile config migrator hook
  (`install_profile_config_migrator`, `migrate_profile_config_if_outdated`), a shared atomic
  mode-preserving `write_config_text` helper, and best-effort invocation.
- `crates/cli/src/config_cmd.rs` adds silent non-interactive
  `migrate_profile_config_if_outdated` reusing the full versioned `migrate_config` ladder with
  output suppressed; `crates/cli/src/main.rs` installs the hook at CLI startup.
- Config-only clones (`--clone`/`--clone-from`) and `hermes profile import` migrate outdated
  `config.yaml` before publication (consistent with upstream `_migrate_profile_config_if_outdated`),
  while `--clone-all` snapshots remain byte-for-byte unchanged apart from explicit
  runtime/history/channel stripping.

### Profile transfer compatibility and exclude lists

- `crates/config/src/profile_transfer.rs`:
  - default-profile export root allow-list adds `kanban.db`, `kanban/`, and `import-sync.json`
    (plus the existing `.env.example`, `profile.yaml`, `mcp.json`, `distribution.yaml`), so
    portable snapshots carry board/sync state;
  - named and default exports drop exact `gateway-connections.json`,
    `gateway-connection-tokens.json`, `backend_migration.json` stores and their sidecar copies
    (`gateway-connections.json.*`, `gateway-connection-tokens.json.*`,
    `gateway-connection.json.*`) alongside the existing credential path rules;
  - `--clone`/`--clone-from --sync-imports` copies `import-sync.json` (external agent-tree
    pointer, never a link to the source profile).

### Interactive setup offer, `hermes import-agent` and `--sync`

- `crates/cli/src/migrate_agent_setup.rs` (port of `setup_agent_import.py`'s interactive offer):
  - bare `hermes migrate` on a TTY now shows the "Coming from another agent?" offer with the
    detected sources, `Import your setup from <labels>?` yes/no prompt (76-column context
    description), an all-checked multi-source checklist, the catalog-plugin install/enable step,
    and per-pick preview/import; non-TTY sessions keep the detected-sources report unchanged;
  - `hermes setup`'s full wizard runs the same offer before its model section when the console is
    a TTY;
  - terminal prompts, plugin presence/install/enable/update and per-source import are injectable
    traits (`SetupTerminal`, `PluginInstaller`, `ImportRunner`), so tests record the exact
    dialogue/side effects without a TTY, network install or child process;
  - catalog failures print upstream's `The 'agent-importers' plugin could not be installed/enabled`
    warning and skip imports; an import exiting `2` (plugin predates the importer) triggers one
    `hermes plugins update agent-importers` retry; the offer returns the comma-joined labels whose
    import changed `config.yaml` or `.env` (OpenClaw setup picks pass `--migrate-secrets`).
- `crates/cli/src/main.rs` exposes `hermes import-agent [<agent>]` with `--source`, `--dry-run`,
  `--overwrite`, `-y/--yes`, `--migrate-secrets`, `--activate-routines`, `--bot <name>`,
  `--sync` and hidden `--from-setup`; without an agent it runs the single detected source or
  reports the candidates, and no detected source prints the named commands.
- `crates/cli/src/migrate_agent_sync.rs` ports `hermes import-agent --sync`:
  - reads `import-sync.json` (sorted agent keys, optional agent filter), compares the freshly
    computed source digest against the recorded digest, skips unchanged sources and previews +
    applies changed ones prompt-free; `--dry-run` previews without writing;
  - `skill_digests` are recorded in the manifest alongside `imported_skills`; sync refreshes a
    previously imported skill in place only while its destination still matches the recorded
    digest, so user-created/modified skills keep normal conflict semantics (`--overwrite` forces);
  - manifests without `skill_digests` (the legacy `imported_skills` list) trust their listed
    skills for in-place refresh, and manifests using the newer upstream `imported_skills` object
    (`name -> digest`) are read as recorded digests.
- Bare `hermes import-agent` with several detected sources prompts on a TTY with a numbered
  choice through the injectable `Console` seam (`choose_detected_source`,
  `run_import_agent_with_console`); non-interactive sessions keep the deterministic candidate
  listing. `hermes migrate openclaw` / `hermes import-agent` accept `--no-backup`.

### OpenBot database import (`openbot.db`)

- `crates/cli/src/migrate_openbot_db.rs` reads the OpenBot desktop database read-only
  (`SQLITE_OPEN_READ_ONLY`, with a scratch-copy fallback deleted after the read when a live
  lock/WAL blocks it), discovering tables/columns from `sqlite_master` with column aliases and a
  10k-row per-table bound:
  - `agents` descriptions/instructions become `SOUL.md` (or memory when already set), memories and
    user facts map to `MEMORY.md`/`USER.md`, and `mcpServers`/`mcp_servers` maps go through the
    existing secret-stripping MCP sanitizer;
  - `routines`/`schedules` rows (JSON schedules, flat cron/expr/interval/interval_minutes/every
    columns, timezone, agent association) become paused cron jobs or active with
    `--activate-routines`, with source-specific paused reason; unscheduled routines warn; `--bot`
    filters DB agents/routines and workspace directories;
  - chat/message tables are counted and reported as staying in OpenBot (never imported); a
    malformed database warns when a workspace is present and errors when it is the only source;
  - `OpenBotStore` is the injectable SQLite seam; `build_openbot_with_store` lets unit tests feed
    an in-memory state without a database file.
- `crates/cli/src/migrate_agent.rs`'s `build_openbot` combines `Agents/` workspaces and
  `openbot.db` (accepting a profile root directory, an `Agents/` directory, or an explicit
  `openbot.db` path) through that store.

### Agent import migration (`hermes migrate`)

- `crates/cli/src/migrate_agent.rs` (bounded local port of `setup_agent_import.py`,
  `migrate.py`, and the offline part of the `agent-importers` plugin):
  - source detection mirrors the six upstream sources and their directories/export globs:
    OpenClaw (`.openclaw`/`.clawdbot`/`.moltbot`), Claude Code (`.claude`), Codex CLI (`.codex`),
    Cursor (`.cursor`), Grok Bot (macOS/Windows/Linux app dirs or `Downloads/grok-bot-export*`),
    and OpenBot (desktop dirs or `OpenBot/Agents`);
  - bare `hermes migrate` reports detected sources and the named command to run (non-interactive
    wording matches upstream); named subcommands `openclaw`, `claude-code`, `codex`, `cursor`,
    `grok-bot`, and `openbot` accept `--source`, `--dry-run`, `--overwrite`, `-y/--yes`,
    plus `--migrate-secrets` for OpenClaw and `--activate-routines`/`--bot` for Grok
    Bot/OpenBot;
  - previews list every planned item and always precede writes; non-interactive sessions stop at
    preview unless `--yes`; `--dry-run` never touches disk;
  - Grok Bot / OpenClaw routine and metadata handling above; OpenBot import remains workspace-only.
  - Claude Code imports `CLAUDE.md` memory entries, `permissions.allow`/`deny` Bash rules to
    `command_allowlist`/`approvals.deny`, `mcpServers` from `settings.json` and
    `~/.claude.json`, and `skills/*` into `skills/claude-code-imports/`, and registers a digest
    in `import-sync.json`;
  - Codex imports `AGENTS.md`, `memories/*.md`, skills, and `config.toml [mcp_servers.*]` (using
    the existing `toml` parser), with `import-sync.json` registration;
  - Cursor imports `AGENTS.md`, `rules/*.md|*.mdc` (frontmatter stripped), `mcp.json`
    `mcpServers`, recursive `skills/**` folders containing `SKILL.md`, and registers sync state;
  - OpenClaw imports workspace `SOUL.md`, `MEMORY.md`/`USER.md`/daily memory, skills, model
    (`agents.defaults.model`) and behavior mappings (max turns, verbose, reasoning effort,
    compression, human delay, timezone, terminal timeout/backend/image/cwd, approvals mode,
    browser CDP/headless), MCP servers, and allowlisted env/provider/channel secrets only with
    `--migrate-secrets`;
  - Grok Bot imports instructions/role, memories/user facts, MCP servers, inline skill file
    bundles or local skill paths, refuses credential-looking export keys, and warns about
    unported routines;
  - OpenBot imports workspace personas/memories/skills/MCP config and `openbot.db` agents,
    memories, user facts, MCP config and scheduled routines (read-only database, `--bot`
    filtering, paused/activated cron jobs with timezone; chats reported as staying in OpenBot,
    unscheduled routines warned);
  - MCP entries from every importer strip secret-looking env/header names (`*_TOKEN`, `*_SECRET`,
    `*_API_KEY`, `Authorization`, cookies, passwords, ...) and list them in the preview/report;
    conflicts skip by default and replace with `--overwrite`.

## Tests added / updated

- `crates/config/src/profile_channels.rs` unit tests: env/config/state stripping, shared
  tool-prefix behavior, configured-platform and shared-credential detection.
- `crates/config/src/profile_provision.rs` unit tests: MCP normalization (header/oauth/stdio/
  invalid), bearer-token env persistence and rejected-entry skipping, model pinning/validation,
  `keep_skills` filtering and idempotence.
- `crates/config/src/profile_create.rs` unit tests: clone channel stripping/opt-in, channel-state
  removal on `--clone-all`, `--sync-imports` manifest copy, `--clone-channels` refusal without a
  clone.
- `crates/config/src/profile_transfer.rs` unit tests: new default export allow-list entries,
  gateway-connection/backend-migration credential-store exclusions and sidecar recognition.
- `crates/cli/tests/profile_provision_cli.rs`: end-to-end channel stripping/`--clone-channels`/
  `--clone-all` state, fresh bundled-skill seeding + MCP/model/`--keep-skills` provisioning,
  invalid MCP JSON rejection, provider rejection, clone/import config migration consistency vs
  `--clone-all` snapshot preservation, `--sync-imports`.
- `crates/cli/tests/migrate_agent_cli.rs`: bare source detection, Claude Code / Codex / Cursor
  dry-run + apply + conflicts/overwrite + sync manifests, OpenClaw mappings/secret gating plus
  SecretRef/template resolution, allowlist, TTS and auth-profile metadata, Grok Bot credential
  refusal and scheduled/event routine import (paused + activated), OpenBot workspace import and
  `openbot.db` agents/memories/MCP/routine/chat-notice import with `--bot` filtering and
  `--activate-routines`.
- `crates/cli/tests/migrate_agent_import_cli.rs`: `hermes import-agent` preview/apply, `--sync`
  unchanged skip, dry-run preview, memory merge + imported skill refresh, user-modified skill
  preservation, missing manifest/filter and bare single-source/none detection.
- `crates/cli/src/migrate_agent_setup.rs` unit tests: single/multi-source offer dialogue,
  description/checklist wiring, decline, refused-enable warning, exit-2 update retry and
  config/env change reporting through fake terminal/installer/runner seams.
- `crates/cli/src/migrate_agent.rs` unit tests: multiple detected sources prompt through the
  injectable console (choice, invalid-number re-prompt, EOF), custom provider API-mode
  normalization/well-known filtering.
- `crates/cli/src/migrate_agent_sync.rs` unit tests: legacy list and object manifest skill
  parsing with `skill_digests` precedence.
- `crates/cli/src/backup_cmd.rs` unit tests: deterministic pre-migration backup creation,
  permissions/prefix pruning isolation from pre-update/handmade zips, and empty/missing roots.
- `crates/cli/tests/migrate_agent_cli.rs`: OpenClaw custom provider catalogs + conflict/overwrite,
  messaging allowlists/platform fields with secret gating, TTS asset copy, archived workspace
  docs/config slices with no archived token leakage, pre-migration backup creation and
  `--no-backup`/dry-run controls.
- `crates/cli/tests/migrate_agent_import_cli.rs`: legacy pre-digest manifest refresh, object
  manifest refresh + user-edit guard, non-interactive multiple-source candidate report.
- `crates/cli/src/migrate_openbot_db.rs` unit tests: schema alias discovery, memories/MCP/
  schedule mapping, read-only non-mutation and malformed database error; `migrate_agent.rs` unit
  test for the injected `OpenBotStore` seam.
- `crates/cli/tests/profile_provision_cli.rs`: launch credential mirroring, `--isolated-auth`,
  `--no-credentials` and clone refusal.
- `crates/cli/tests/migrate_cli.rs`: updated bare `migrate` expectation (detection report).
- `crates/gateway/src/api_server/dashboard/admin_tests.rs`: dashboard profile create
  `clone_channels`, `soul`, model/provider, `mcp_servers`, `keep_skills`, `hub_skills` installer
  seam, invalid-provider/invalid-MCP handling and dry-run fields.
- `crates/gateway/src/api_server/dashboard/profile_depth_tests.rs`: recording hub-skill installer
  payloads/warnings, wrapper alias lifecycle and run-elsewhere refusals.
- Existing profile lifecycle, config-depth CLI, dashboard admin, and session-import exact-ID
  tests were kept intact and re-run.

## Known gaps

- The `soul` create field is accepted by the dashboard, not exposed as a CLI flag; model
  inheritance for unpinned clones and provider-specific credential pool merging beyond the
  single-use OAuth strip remain narrower than upstream.
- Hub skill provisioning spawns asynchronous installs through the injectable dashboard seam and
  returns their pids; bundled-skill sync only runs when a bundled skill source directory is
  configured.
- Channel inventory is the bounded static platform/prefix table (no dynamic plugin
  `shared_env_prefixes`/`credential_exclusive` registry evaluation). `--clone-channels` refusal
  reads the live default gateway's recorded `served_profiles` through `multiplexer_served`; the
  Rust gateway does not yet answer control-socket hot-serve/unserve notifications for profile
  create/rename/delete.
- Config migration for library-only callers that bypass the CLI (for example dashboard unit tests
  constructing `Profiles` directly) requires the host process to install the migrator hook;
  `--clone-all` snapshots stay unmigrated by design.
- Agent importer gaps: OpenClaw `--preset`/`--include`/`--exclude`, `--workspace-target`,
  `--skill-conflict rename`, `report.json`/`summary.md`/`MIGRATION_NOTES.md` output and directory
  archival (`extensions/`, `cron/`, workspace hooks) are not ported; TTS asset copying covers
  `workspace/tts/` only; deep channel archives omit secret-named keys. OpenBot event/trigger
  routines without a schedule are warned/skipped and chats/provider accounts stay in OpenBot
  (per upstream docs); `hermes import-agent` without an agent reports multiple detected sources
  non-interactively instead of prompting (TTY sessions prompt).
- Profile transfer archive export remains the existing in-memory tar.gz implementation (1 GiB /
  100k member caps, no Windows read-only/NTFS junction cleanup seams).
