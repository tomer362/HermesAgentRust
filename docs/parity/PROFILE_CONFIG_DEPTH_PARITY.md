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
    (a racing publish wins with the standard exists error; staging cleans up);
  - extraction runs a final real-resolved containment pass across archive symlinks after every
    link exists, its staging guard clears read-only bits before removal on every exit path, and
    create/import publication serializes in-process;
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
- profile export/import and desktop overlay read above;
- wrapper alias lifecycle through an injectable `ProfileAliasManager` seam: create/import create
  the wrapper, rename removes the old alias and creates the new one, delete removes it, and dry
  runs never touch aliases. The wrapper implementation moved from the CLI to
  `crates/config/src/profile_alias.rs` so both surfaces share it;
- async Skills Hub installs for `hub_skills` through the injectable
  `ProfileHubSkillInstaller` seam (default spawns detached
  `hermes -p <name> skills install <identifier> --yes` and reaps the child); the response returns
  `hub_installs` `{identifier, pid}` entries and a warning when spawning fails.

`profiles_extras.rs` ports the remaining profile detail routes with injectable seams:
`GET /api/profiles/{name}/setup-command`, `POST /api/profiles/{name}/open-terminal`,
`PUT /api/profiles/{name}/model` (provider validation + comment-preserving model pinning) and
`POST /api/profiles/{name}/describe-auto` (preserves user-authored descriptions unless
`overwrite`).

### Multiplexer served set, run-elsewhere gates and gateway stop

- `crates/config/src/multiplexer_served.rs` is a bounded port of upstream
  `gateway_multiplex_served.py`: `recorded_served_profiles` only trusts `gateway_state.json`
  `served_profiles` while the default root has a live verified gateway pid record;
  `profile_served_now`, `served_profile_unserved_platforms`, `served_profile_ingress_urls` and
  `format_ingress_url_lines` expose the same runtime view. `profile_channels::clone_channels_refusal`
  now reads that seam, and `Profiles::create_with_report` returns `served_now` so CLI create
  prints the upstream "served now" / "gateway restart" next-step line when a live multiplexer
  recorded a served set.
- `profiles_run_elsewhere::run_elsewhere_refusal` joins the marker helpers. Dashboard profile-work
  routes (cron, profile session fan-out/sidebar, files, Webapp and session tickets) resolve
  through `scope::resolve_requested_gated` and answer 409 with the marker message, including the
  dashboard's own profile when omitted; backend migration keeps its target resolution and answers
  the upstream structured 409 (`ok: false`, `error: "blocked"`, blockers) before any move/undo.
- `gateway_pid::force_kill` now escalates on every platform (SIGKILL on Unix, `taskkill /PID /T
  /F` on Windows; graceful Windows terminate uses `taskkill /PID /T`). `profile_remove` exposes
  the injectable `GatewayStopHooks` trait plus `stop_gateway_with` so the SIGTERM → 20 × 500 ms
  poll → force-kill sequence is deterministic in tests without real signals or sleeps.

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

### Cross-platform clone/remove and credential mirroring

- `crates/config/src/profile_remove.rs` replaces the plain `remove_dir_all` with
  `remove_tree_with_retry` (three attempts, injectable sleeper, owner-write fallback for 0555/0444
  trees and Windows read-only files, never following symlinks). Profile delete, stale-staging
  repair, create staging cleanup and import runtime/staging cleanup share it.
- `crates/config/src/profile_clone.rs` preserves symlinks on Windows (`symlink_file`/`symlink_dir`)
  and detects/re-creates NTFS directory junctions (skipping dangling ones, never traversing them),
  so a junctioned skill stays one external candidate and an excluded root junction stays excluded;
  `profile_transfer` treats junctions as links for export instead of duplicating their trees.
- `crates/config/src/profile_provision.rs` ports launch credential mirroring: fresh profiles copy
  the launch `.env` over the seeded placeholder (channel keys stripped unless `--clone-channels`),
  merge missing `stt`/`tts`/`voice` sections comment-preservingly, inherit the launch model seed
  unless `--no-credentials`, and copy `auth.json` only when isolated (`--isolated-auth`) or when
  the source is a named/cloned profile (single-use OAuth grants stripped; subscription-login
  warnings use upstream wording). `CreateOptions` exposes `launch_home`, `mirror_credentials` and
  `share_auth`; `create_with_report` returns the `mirrored` receipt for the CLI and dashboard.
- CLI `hermes profile create` adds `--isolated-auth` and `--no-credentials` (the latter refused
  with `--clone*` using upstream wording); dashboard `POST /api/profiles` accepts
  `mirror_credentials` / `share_auth` and returns `mirrored`.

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
  seeding, launch model + selected endpoint inheritance, launch credential mirroring (`.env`
  channel stripping, voice merge, isolated auth with OAuth-grant stripping + named-source warning,
  `--no-credentials`, existing `.env` preservation), markerless collision refusal, legacy
  marker listing/repair, staging cleanup, identity write mode/symlink safety.
- `crates/config/src/profile_remove.rs` unit test: read-only tree removal with injectable sleeper
  and symlink non-traversal.
- `crates/config/src/profile_transfer.rs` unit tests: read-only staging cleanup on failed import,
  name inference/multi-root wording, uppercase/copy credential stores, symlinked text redaction.
- `crates/cli/tests/profile_provision_cli.rs`: fresh create credential mirroring / `--isolated-auth`
  / `--no-credentials` / clone refusal.
- `crates/config/src/config_validation.rs` unit tests: malformed providers/fallback/voice/timezone,
  clean shorthand configs, quoted container remedies.
- `crates/cli/tests/profile_config_depth_cli.rs`: end-to-end create/soul/agents/export/import
  round-trip with secret scrub and collision refusal, legacy list/repair, managed default export
  path, skin fork palette + symlinked skin, migrate rendered-personality scrub + managed strip,
  doctor structural diagnostics.
- `crates/gateway/src/api_server/dashboard/admin_tests.rs`: dashboard soul/description/rename/
  export/import/desktop-overlay routes and guards; hub-skill installer seam in create.
- `crates/gateway/src/api_server/dashboard/profile_depth_tests.rs`: wrapper alias lifecycle on
  create/rename/import/delete and dry-run guards, recording hub-skill installer success/failure
  payloads+warning, cron/profile-run-elsewhere 409 gates and backend migration structured 409.
- `crates/config/src/multiplexer_served.rs` unit tests: live-pid requirement, empty vs missing
  served set, unserved platform map and ingress URL filtering/formatting.
- `crates/config/src/profile_channels.rs` unit test: clone-channels refusal from the live
  multiplexer served set.
- `crates/config/src/profile_remove.rs` unit tests: stop escalation after the poll window,
  graceful stop, already-stopped short circuit via injectable hooks.
- `crates/cli/tests/profile_provision_cli.rs`: create next-step output for none / served-now /
  restart-needed multiplexer states.
- Existing tests preserved (`profile_lifecycle`, `profile_show`, `profile_env`, `config_cli`,
  `doctor_cli`, dashboard `admin_tests`).

## Known gaps

- Dynamic plugin channel-inventory hooks (plugin platform `shared_env_prefixes` /
  `credential_exclusive` evaluation) remain unported; See
  `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md` for the bounded clone/provision/agent
  import slice and its gaps.
- Library-only config migration requires the CLI-installed hook; dashboard unit tests constructing
  `Profiles` directly do not auto-migrate until a host process installs it.
- Live multiplexer control-socket hot-serving (`rescan-profiles` / `serve-profile` /
  `unserve-profile` notifications on create/rename/delete and rename-time route rekeying) is not
  ported; the gateway publishes its served roster and the CLI reads it through
  `multiplexer_served`, but Rust profile create/rename/delete do not signal a running gateway.
  Dashboard profile model pinning/describe-auto/setup-command/open-terminal and wrapper alias
  lifecycle are ported (see above).
- Archive export builds entries in memory and caps expansion at 1 GiB / 100k members; Windows
  junction re-creation uses `cmd /C mklink /J` from safe Rust (no unsafe WinAPI) and symlink
  creation still needs the OS symlink privilege. Mirroring copies config/env/auth/voice sections;
  provider-specific credential pool merging beyond the single-use OAuth strip is unchanged and
  archive staging cleanup does not add a dedicated NTFS junction pre-pass.
- Doctor structural validation reports warnings/errors using Rust's IANA tz database; the
  Python interpreter's `zoneinfo` availability check has no separate analogue.
