# Profile and configuration lifecycle depth

Upstream pinned at `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`:
`hermes_cli/profiles.py`, `profiles_initialization.py`, `profiles_export_scrub.py`,
`profiles_config.py`, `profile_cmd.py`, `profile_model_seed.py`,
`hermes_cli/config.py`, `config_value_checks.py`, `config_migrations.py`,
`hermes_cli/skin_cmd.py`, and `hermes_cli/web_routers/profiles.py`.
See also `SESSION_IMPORT_MIGRATION_DEPTH_PARITY.md` for profile identity rekey/purge, clone/import
config migration, `--sync-imports`, Relay config migration, and profile transfer compatibility.

## Implemented

### Profile identity, repair and selection

- `crates/config/src/profile_config.rs`:
  - public identity constants (`SOUL_FILE`, `AGENTS_FILE`, `ENV_FILE`, `PLACEHOLDER_ENV`,
    `DEFAULT_SOUL_MD`);
  - `read_identity_text` / `write_identity_text` for `SOUL.md` and `AGENTS.md` (64 KiB cap,
    regular non-link files, atomic temp+persist, existing mode preserved, new files 0644);
  - fresh-layout seeding of the owner-only `.env` placeholder and default `SOUL.md`;
  - legacy repair helpers and `backfill_profile_envs` (named profiles missing `.env`).
- `crates/config/src/profile_create.rs`:
  - fresh profiles seed the `.env` placeholder (0600) and default `SOUL.md`, with the
    `--no-skills` marker text;
  - fresh profiles inherit only the launch profile's `model` block and the selected custom
    `providers` / `custom_providers` entry, copied as written (never linked, other config stays
    fresh);
  - marker-less existing directories are refused with a named identity error instead of a
    generic collision; hidden staging still publishes with one rename and rolls back cleanly.
- `crates/config/src/profiles.rs`:
  - listing and resolution accept every upstream identity marker
    (`config.yaml`, `.env`, `SOUL.md`, `profile.yaml`, `auth.json`, `state.db`) so legacy/marker
    profiles remain selectable;
  - `Profiles::repair` backfills missing identity files and removes stale
    `.<name>.staging-*` trees left by a crashed create; exposed as `hermes profile repair`.
- CLI identity editing (`crates/cli/src/profile_cmd.rs`, `crates/cli/src/main.rs`):
  `hermes profile soul <name> [--text TEXT | --file PATH] [--agents]` reads or atomically
  replaces `SOUL.md` / `AGENTS.md`.
- Shell completion profile directory (`crates/cli/src/main.rs`,
  `crates/cli/src/completion.rs`, `crates/cli/tests/completion_cli.rs`) resolves the selected
  state root (including when `--state-dir` points at a selected `profiles/<name>` directory,
  `--profile` is passed, or `HERMES_RUST_HOME` supplies it) and completes profiles under
  `<state-root>/profiles` instead of the hardcoded upstream default.

### Export / import archives

- `crates/config/src/profile_transfer.rs` (self-contained ustar/PAX `.tar.gz` writer and reader,
  no new external archive crate; `flate2` was already in the lockfile):
  - export stages nothing in the live tree; named exports drop credential stores and writer
    copies at every depth (`auth.json`, `.env`, `.op.env`, vault/pairing/webapp/browser/OS
    credential dirs, `.bak` copies), while default-profile exports use the upstream root
    allow-list (`config.yaml`, `SOUL.md`, `AGENTS.md`, memories, skills, cron, ...);
  - text exports (`.md`, `.yaml`, `.json`, config copies, ...) mask `{"encoding","value"}`
    envelopes and pass through the caller's redaction pass (`hermes_tools::redact` in the CLI
    and dashboard), including materialising redacted symlinked text without touching the source;
  - output is written to a sibling temp file, fsynced, then renamed; default exports use
    `profile-exports/<name>-<timestamp>.tar.gz`, refuse symlinked or foreign-owned export dirs,
    fall back outside Git checkouts, and fail closed when every candidate is inside a checkout;
  - import extracts into a hidden `0700` staging dir beside the target, rejects traversal,
    absolute/drive paths, duplicate members, hardlinks/device nodes, escaping or colliding
    symlinks; removes runtime trees (`installs`, `tools`, `cache`, `.hermes-runtime`, `bin`,
    `node_modules`, models, `profiles`, ...), tightens `config.yaml`/`.env`, materialises a
    symlinked `.env` owner-only, repairs missing identity files, and publishes with one rename
    (a racing publish wins with the standard exists error; staging cleans up).
- CLI (`hermes profile export [name] [-o PATH]`, `hermes profile import <archive> [--name NAME]`)
  with upstream wording and best-effort wrapper alias creation on import.
- Dashboard (`crates/gateway/src/api_server/dashboard/profiles_admin.rs`):
  `POST /api/profiles/{name}/export`, `POST /api/profiles/import`,
  `GET /api/profiles/{name}/desktop-overlay`.

### Dashboard profile routes

`profiles_admin.rs` now also ports:
- `PATCH /api/profiles/{name}` — rename a named profile (refuses the served profile and
  collisions, stops its gateway, retargets `active_profile`) or set `display_name` for `default`;
- `GET/PUT /api/profiles/{name}/soul` — presence-aware read (`exists` distinguishes absent from
  empty) and atomic write preserving the existing mode;
- `PUT /api/profiles/{name}/description` — user-authored description metadata
  (`description_auto: false`);
- profile export/import and desktop overlay read above.

### Managed configuration & migration reconciliation

- `crates/config/src/managed.rs`: `strip_managed_leaves` and `strip_managed_text` (comment-
  preserving removal of administrator-pinned leaves).
- `hermes config migrate`:
  - step 34 now scrubs `agent.system_prompt` when it verbatim-equals a rendered built-in or
    user-defined personality prompt (root `personalities` then `agent.personalities` overlay,
    neutral aliases and scalar normalization mirrored from upstream) in addition to resetting
    `display.personality`;
  - interactive required-env prompts, new-optional-env offers (masked for password entries) and
    skill-setting offers run through the injectable console (`config_interactive.rs`);
  - bulk writes drop managed-pinned leaves before persisting and print the upstream
    "managed setting(s) were not saved" note.
- Dashboard `PUT /api/config` refuses updates to administrator-pinned keys with a 400 naming the
  managed source.
- `crates/config/src/config_validation.rs`: structural config validation (custom provider shape,
  fallback model, voice modes, IANA timezone, provider-like root keys, quoted container slots)
  wired into `hermes doctor` under `◆ Config Structure`.

### Skin CLI robustness

`crates/cli/src/skin_cmd.rs`:
- forking a built-in `-custom` skin carries the complete built-in palette and tool prefix
  instead of only the edited token;
- skin writes resolve symlinked dotfiles-managed skin files (the link stays a link), preserve an
  existing file's mode, fsync the temp file and parent directory, and ignore malformed user skin
  files without a `name` mapping field.

## Tests added

- `crates/config/src/profile_channels.rs` / `profile_provision.rs` unit tests and the CLI/dashboard
  tests listed in `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md` cover channel stripping,
  MCP/model/`keep_skills` provisioning, transfer excludes and config migration consistency.
- `crates/config/src/profile_transfer.rs` unit tests: credential path/store-copy matching, tar.gz
  round-trip with PAX long names/symlinks, secret-envelope masking, traversal rejection, export
  exclusion/scrub/import round-trip with permissions, default root allow-list, escaping-symlink
  and traversal archive refusal.
- `crates/config/src/profile_create.rs` / `profiles.rs` unit tests: fresh `.env`/`SOUL.md`/marker
  seeding, launch model + selected endpoint inheritance, markerless collision refusal, legacy
  marker listing/repair, staging cleanup, identity write mode/symlink safety.
- `crates/config/src/config_validation.rs` unit tests: malformed providers/fallback/voice/timezone,
  clean shorthand configs, quoted container remedies.
- `crates/cli/tests/profile_config_depth_cli.rs`: end-to-end create/soul/agents/export/import
  round-trip with secret scrub and collision refusal, legacy list/repair, managed default export
  path, skin fork palette + symlinked skin, migrate rendered-personality scrub + managed strip,
  doctor structural diagnostics.
- `crates/gateway/src/api_server/dashboard/admin_tests.rs`: dashboard soul/description/rename/
  export/import/desktop-overlay routes and guards.
- Existing tests preserved (`profile_lifecycle`, `profile_show`, `profile_env`, `config_cli`,
  `doctor_cli`, dashboard `admin_tests`).

## Known gaps

- Credential mirroring/auth sharing (`mirror_credentials`, `share_auth`, `--isolated-auth`,
  `--no-credentials`, voice/auth mirroring), hub skill installs (reported as a warning), and
  dynamic plugin channel-inventory hooks remain open; see
  `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md` for the bounded clone/provision/agent
  import slice and its gaps.
- Library-only config migration requires the CLI-installed hook; dashboard unit tests constructing
  `Profiles` directly do not auto-migrate until a host process installs it.
- Dashboard profile model pinning (`PUT /api/profiles/{name}/model`), describe-auto, wrapper
  alias creation/removal on dashboard rename/import, setup-command/open-terminal, and live
  multiplexer hot-serving remain unported.
- Archive export builds entries in memory and caps expansion at 1 GiB / 100k members; Windows
  extraction cleanup of read-only files and NTFS junction recreation are not covered.
- Doctor structural validation reports warnings/errors using Rust's IANA tz database; the
  Python interpreter's `zoneinfo` availability check has no separate analogue.
