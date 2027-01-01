# Packaging and operations parity notes

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). This slice covers the
packaging/operations commands that were previously stubs or absent in the Rust CLI:
full backup/restore, uninstall, update verification/repair, project verify and the
supply-chain security audit.

## Implemented in this slice

### Full backup archive and restore (`hermes backup`, `hermes import` / `restore`)

Upstream references: `hermes_cli/backup.py`, `hermes_cli/backup_restore.py`,
`hermes_cli/backup_atomic.py`, `hermes_cli/backup_integrity.py`,
`hermes_cli/subcommands/backup.py`, `hermes_cli/subcommands/import_cmd.py`,
`hermes_cli/archive_safe.py`.

- `crates/cli/src/backup_archive.rs` adds a self-contained ZIP writer/reader
  (stored or deflated entries, CRC-32 checked on read), safe archive-path
  validation, SHA-256 helpers, atomic file publication and SQLite
  snapshot/integrity helpers (`VACUUM INTO` snapshot, header + `PRAGMA
  integrity_check` verification).
- `crates/cli/src/backup_cmd.rs`:
  - preserves the existing `--quick` snapshot behavior and manifest shape;
  - full backups (`hermes backup [-o PATH] [-k N]`) archive the selected profile
    with upstream-style exclusions (`hermes-agent` at the profile/root level,
    `backups`, `state-snapshots`, `checkpoints`, `browser-profiles`,
    `browser-profile`, `node_modules`, `.git`, `__pycache__`, venvs, caches,
    PID/lock files, SQLite sidecars, bytecode), hash SQLite members through a
    consistent snapshot, and write a `.hermes-backup-manifest.json`
    (`format: "hermes-rust-backup"`, `version: 1`, `created_at`, per-file
    `path`/`size`/`sha256`);
  - writes archives atomically with owner-only mode, resolves the default
    `~/hermes-backup-<timestamp>.zip` name, and prunes older default-named
    `hermes-backup-*.zip` archives beyond `--keep` (`0` keeps everything);
  - `hermes import <zip>` (alias `hermes restore`) validates the ZIP CRC-32 of
    every member, requires and verifies the manifest, rejects duplicate/extra/
    missing members and unsafe paths (absolute, drive, backslash, `..`, NUL),
    and integrity-checks archived SQLite databases before touching live files;
  - supports `--dry-run` (validation + plan, no writes), interactive
    confirmation when existing config/env is present (`--force` skips), skips
    host runtime-state files (`gateway_state.json`, PID/lock files, SQLite
    sidecars), restores secret/config files with `0600`, and publishes each file
    atomically through a rollback journal (failure mid-publish restores every
    already-replaced file and removes newly created files/directories).

### Uninstall (`hermes uninstall`)

Upstream references: `hermes_cli/uninstall.py`,
`hermes_cli/data_cleanup.py`, `hermes_cli/subcommands/uninstall.py`.

- `crates/cli/src/uninstall_cmd.rs` implements the safety and planning slice:
  - proves the selected home is a Hermes home (`config.yaml` with Hermes keys or
    `_config_version`, `auth.json` providers, Hermes SQLite store, `profiles/*`
    with Hermes configs, or `.hermes-data-removed`) and refuses filesystem roots,
    the user's home/ancestors, files, non-Hermes directories, and symlinked
    homes on full removal;
  - `--data` removes only the active home's user data, leaves installed
    runtime/shared directories (`profiles/`, `tools/`, `bin/`, `cache/`,
    `node/`, `runtimes/`, `models/`, locks, `active_profile`) on the default
    root and leaves sibling profiles intact; writes `.hermes-data-removed`;
  - `--full` removes the selected profile; on the default root named profiles
    are preserved unless `--remove-profiles` is given (matching upstream's
    unattended `--yes` behavior);
  - supports `--dry-run`, `--yes`, `--gui-summary` (JSON artifact/profile
    summary), `--gui` (bounded no-GUI result), and the interactive keep-data /
    full / cancel menu with a typed `yes` final confirmation.

### Update / repair verification surface (`hermes update`)

Upstream references: `hermes_cli/subcommands/update.py`,
`hermes_cli/update_cmd.py`, `hermes_cli/steward.py`,
`hermes_cli/_install_repair.py`, `hermes_cli/_update_takeover.py`.

- `crates/cli/src/update_cmd.rs` provides an injectable metadata/artifact
  verification surface:
  - metadata source is a local JSON file or HTTP(S) URL (`--metadata`, or
    `HERMES_UPDATE_METADATA_URL`); artifacts may use a URL or local path
    (`--artifact` overrides), with platform selection (`platform: None`, `*`,
    `any`, or an OS/arch key, optionally `--platform`) and channel matching;
  - `--check` reports availability (`--json` supported), `--plan` prints the
    update plan, `--verify` checks the installed artifact against the metadata
    SHA-256, `--dry-run` writes nothing, and default apply/`--repair` validates
    artifact size and SHA-256 before any write;
  - target names are constrained to a single safe filename; existing artifacts
    are never replaced without `--yes` or a typed `yes` prompt; replacement is
    atomic, keeps a `.pre-update-<timestamp>.bak` copy unless `--no-backup`,
    preserves executable bits, and rejects checksum/size mismatches before
    touching the target.

### Project verification (`hermes verify`)

Upstream references: `hermes_cli/verify_cmd.py`,
`hermes_cli/subcommands/verify.py`, `agent/verify/{environment,recipes,runner}.py`.

- `crates/cli/src/verify_cmd.rs` ports:
  - static recipe detection in upstream order (Node/package managers/frameworks,
    Python frameworks, Go, Rust, Java/Gradle, Makefile, docker-compose), recipe
    camelCase/alias loading and `.hermes/environment.json` save/load;
  - `--detect-only`, `--save`, `--skip-start`, repeatable `--phase`, `--port`,
    `--timeout`, `--ready-timeout`, `--json`;
  - bootstrap -> build -> test phases with bounded timeout and output tail,
    start command with IPv4 loopback HTTP readiness polling and process-group
    teardown (Unix), compose live-container refusal probe, JSON and human
    reports, and upstream exit codes (0 pass, 1 no recipe/failed phase, 2 bad
    path).

### Supply-chain audit (`hermes security audit`)

Upstream references: `hermes_cli/security_audit.py`,
`hermes_cli/subcommands/security.py`.

- `crates/cli/src/security_cmd.rs` discovers exact `name==version` pins from
  plugin `requirements.txt` / `requirements-dev.txt` / `pyproject.toml` and
  pinned `npx`/`uvx` MCP servers in `config.yaml`, batch-queries OSV, fetches
  vulnerability details, filters with `--fail-on`, renders JSON/human reports,
  accepts `--skip-plugins`/`--skip-mcp`/`--skip-venv`, and injects OSV endpoints
  through `HERMES_OSV_BATCH_URL` / `HERMES_OSV_VULN_URL` for loopback tests.

### Gateway service management and diagnostics (`hermes gateway install|uninstall|setup`)

Upstream references: `hermes_cli/gateway.py` (`_cmd_install`, `_cmd_uninstall`,
`systemd_install`, `systemd_uninstall`, `launchd_install`, `launchd_uninstall`,
`generate_systemd_unit`, `get_service_name`, `_profile_suffix`),
`hermes_cli/gateway_launchd.py` (`generate_launchd_plist`), `hermes_cli/gateway_windows.py`
(`get_task_name`, launcher/task XML builders, `install`, `uninstall`),
`hermes_cli/gateway_setup_service.py`, `hermes_cli/service_manager.py` (`detect_service_manager`,
`S6ServiceManager`, `s6_service_up`), `hermes_cli/doctor_platform.py`
(`_check_s6_supervision`, `_check_windows_gateway_autostart`),
`hermes_cli/gateway_bundled_env.py`, `hermes_constants.py` (`get_managed_system`).

- `crates/cli/src/gateway_service/mod.rs` provides a declarative [`ServicePlan`] (directory/file
  writes, removals, commands) for launchd, systemd (user/system), Windows Scheduled Task and s6
  longrun slots. `plan_install`, `plan_uninstall`, `plan_start` and `apply_plan` execute through an
  injectable `CommandRunner` (`SystemCommandRunner` by default). `--dry-run` prints the plan
  without writing files or running commands; `--json` emits plan/outcome JSON. Definitions carry
  explicit `--state-dir`/`--profile`, `HERMES_HOME`, `HERMES_SUPERVISED_CHILD`, deterministic PATH,
  restart/exit policy (`SuccessExitStatus=75`, `RestartPreventExitStatus=78`), launchd
  `KeepAlive SuccessfulExit=false`, and s6 `run`/`finish`/`log/run` scripts (`finish` exits 125 on
  clean exit 0 and EX_CONFIG 78).
- `crates/cli/src/gateway_service/cli.rs` wires `hermes gateway install` (`--force`, `--system`,
  `--dry-run`, `--no-start-now`, `--no-start-on-login`, `--backend`, `--run-as-user`,
  `--if-missing`, `--json`), `uninstall` (`--system`, `--dry-run`, `--backend`, `--json`) and
  `setup` (`--install`, `--decline`, `--start`, `--dry-run`, status/overlay display). Setup consent
  is recorded in `gateway.service_install_choice` only after a successful non-dry-run install, and
  `install --if-missing` honours a recorded `decline`/`install` choice. Uninstall refuses from
  inside a supervised gateway process.
- `crates/cli/src/gateway_service/paths.rs` resolves cross-platform service identities/paths from
  an injected `ServiceContext` (profile suffix, XDG/systemd unit dirs, LaunchAgents, Windows task
  script/Startup folder, s6 scandirs) and refuses to overwrite or remove a definition whose pinned
  `HERMES_HOME` belongs to another install. `HERMES_HOME` extraction covers systemd/launchd/Windows/
  s6 definitions.
- `crates/config/src/managed.rs` ports package-manager managed-install detection (`HERMES_MANAGED`
  env or `.managed` marker, opt-out values) and builds the **managed-install service overlay**
  (`HERMES_MANAGED`, `HERMES_MANAGED_DIR` when present, and bundled-resource pointers
  `HERMES_BUNDLED_PLUGINS`/`SKILLS`/`LOCALES`, `HERMES_OPTIONAL_SKILLS`, `HERMES_TUI_DIR`).
  Managed installs refuse service install/uninstall/setup; generated definitions bake the overlay
  into systemd/launchd/Windows/s6 env blocks.
- `crates/cli/src/gateway_service/supervision.rs` + `doctor_cmd.rs` add service-manager detection
  and supervision checks: under s6, static `main-hermes`/`dashboard` services are probed from the
  root scandir with `s6-svstat -o up`, while per-profile `gateway-*` slots are listed from the
  dynamic scandir (warn + issue when slots exist but none are up; informational when no slot is
  registered). On Windows, `schtasks /Query ... /V /FO LIST` plus Startup-folder entries are
  checked; redundant Startup items alongside a registered Scheduled Task warn and `doctor --fix`
  removes the redundant Startup launchers. Other hosts print no extra section.
- Gateway log wiring: `crates/gateway/src/{serve.rs,api_server/mod.rs}` append lifecycle records to
  `<profile>/logs/gateway.log` through the existing redacting rotator
  (`crates/gateway/src/logging.rs`, 5 MiB × 3 backups): startup/refusal, monitoring runtime state,
  platform roster, API server bind failure/listening/stopped, serving failure and shutdown; the
  detached `gateway start` child now appends stdout to `gateway.log` and stderr to
  `gateway.error.log` (replacing `gateway.stdout.log`).
- `hermes monitoring status` (`crates/cli/src/monitoring_cmd.rs`) reports OTLP traces/metrics/logs
  signal targets, env-backed header names (never values), allowlisted resource attributes and a
  hashed `service.instance.id`, and the built-in exporter availability while keeping the vendor SDK
  line.

### Backup/restore depth (manifestless ZIPs, ZIP64, external state, quick restore)

- `crates/cli/src/backup_archive.rs` now supports ZIP64 entry counts/offsets and
  member bounds (`MAX_ARCHIVE_ENTRIES`, `MAX_MEMBER_BYTES`, total expanded cap,
  decompression bound), preserves Unix mode bits and symlink entries in ZIP
  central-directory metadata, and decodes members with `ZipMember` metadata.
  The manifest's `ManifestFile` gained optional `mode`/`symlink` fields.
- `crates/cli/src/backup_cmd.rs`:
  - holds a cross-process `.backup.lock` while creating full backups, quick
    snapshots and pruning snapshots (rejecting a concurrent operation);
  - archives safe relative symlinks and source modes; retains the existing
    manifest shape with optional metadata;
  - extends quick snapshots to the upstream state-file/directory list
    (`state.db`, project/kanban/response/memory stores, pairing directories),
    supports per-file size caps/oversized tracking (skipping pruning on
    incomplete snapshots), manifest summaries and `/backup snapshot` helpers
    (list/create/restore/prune, numeric ids, traversal refusal).
- `crates/cli/src/backup_external.rs` (new) collects memory-provider state
  outside the profile home from the active provider's plugin manifest,
  `memory.<provider>` `backup_paths`/path-like config values and the
  `~/.<provider>` convention, archives it under `_external/<home-relative>`, and
  reports paths outside home as skipped.
- `crates/cli/src/backup_restore.rs` (new) implements the restore path:
  - accepts manifestless upstream ZIPs (CRC/size validated; Hermes marker
    required) as well as manifest archives, and strips a common
    `.hermes/`/`hermes/` wrapper prefix;
  - restores `_external/` members under the user home with credential files
    owner-only, rejects symlink traversal/unsafe targets, preserves modes and
    recreates safe relative symlinks, follows an existing target symlink instead
    of replacing it, and keeps the existing atomic publish/rollback journal;
  - reserves affected root/profile homes with `gateway.lock` maintenance records
    and refuses restore when a live gateway pid/lock owns the profile;
  - merges live single-use OAuth grants into restored `auth.json` using
    `crates/config/src/oauth_grants.rs` (new, shared with profile cloning) while
    validating auth-store shape/legacy `systems` migration and hard-link
    refusal;
  - restores profile alias wrappers after a successful restore;
  - implements `restore_quick_snapshot` (validated id/manifest, per-file modes,
    `.db` integrity checks, atomic writes, auth merge/refusal tracked as an
    incomplete restore while other files still publish).
- `crates/cli/src/slash.rs` / `interactive.rs` expose `/backup snapshot ...`
  (including numbered restore and prune); `/backup export`/`import` still print
  usage.

### Uninstall cleanup depth

- `crates/cli/src/gateway_service.rs` (new) provides a runner-injectable
  (`HERMES_FAKE_SERVICE_RUNNER` log seam for tests) gateway service lifecycle
  hook: stops standalone pid-file gateways, sweeps launchd gateway plists
  (`ai.hermes.gateway*` and legacy `io.nousresearch.hermes-agent.gateway*`)
  and matching systemd user units, and restarts matching services after update.
- `crates/cli/src/uninstall_cleanup.rs` (new) adds shell-rc PATH cleanup
  (atomic mode-preserving rewrite), wrapper-script removal with marker guards,
  Hermes-managed node/npm/npx symlinks, profile alias wrappers for removed
  profiles, XDG cache always / XDG data on full, macOS Library Hermes entries,
  and dry-run/plan reporting. `--data` remains scoped to home data and skips
  global cleanup.

### Update/repair hooks

- `crates/cli/src/update_cmd.rs` runs pre-update quick snapshots (label
  `pre-update`, keep 1, 1 GiB per-file cap) for the active home and sibling
  profiles before apply/repair unless `--no-backup` is given, runs the
  non-interactive `config migrate` path
  (`config_cmd::migrate_for_update`) for the active home and named profiles, migrates legacy NeMo
  Relay exporter variables per profile (`migrate_relay`), and invokes the gateway service restart
  hook after publishing the artifact.
  Hook failures warn but never fail the update.

### Packaging cleanup depth

- `crates/cli/src/uninstall_cmd.rs` / `crates/cli/src/uninstall_cleanup.rs`:
  - code-checkout removal is bounded to the explicit `HERMES_INSTALL_ROOT` or the upstream
    installer layout `<state-root>/hermes-agent` (never the running executable's directory);
    git checkouts/`.git` worktrees are removable, while sealed trees are refused with upstream
    steward messages derived from `install-stamp.json` (`docker`, `nix`, `apt-termux`,
    `desktop-app`, or `unknown`); `--data` remains allowed on sealed trees and now protects the
    canonical `hermes-agent/` tree;
  - keep-data/full removal covers legacy runtime trees (`node/`, `bin/uv`, `bin/uv.exe`) without
    touching user scripts in `bin/`, plus Windows installer tooling (`git/`, `node/`,
    `gateway-service/`); pre-split runtime cleanup and code removal follow upstream keep-data
    semantics;
  - `--mode gui|lite|full|data` mirrors the non-interactive Python module entrypoint (forces
    non-interactive confirmation and rejects combinations with explicit mode flags);
    hidden `--desktop-userdata <path>` works with data mode, is safety-guarded against containing
    the Hermes/user home, and named profiles ignore desktop userData;
  - `crates/cli/src/uninstall_gui.rs` ports desktop GUI discovery/removal: source-built
    workspace artifacts (`apps/desktop/{dist,release,node_modules}`, `desktop-build-stamp.json`),
    `desktop-installed-apps.json`, packaged app paths per OS (macOS `Hermes.app`, Windows
    per-user/per-machine Program dirs, Linux desktop entries + hicolor icons), Electron
    `userData` paths, `--gui` plan/dry-run/typed confirmation/`--yes`, and a full
    `--gui-summary` JSON shape (`hermes_home`, `gui_installed`, `agent_installed`,
    artifacts/app paths, userdata dir/existence, platform, steward/code_removal_allowed, legacy
    `profiles`). Keep-data removes GUI artifacts and the update install record but preserves
    userData; full removes userData too; agent source, shared workspace `node_modules`,
    config/sessions/.env are preserved;
  - `crates/cli/src/windows_env.rs` + `crates/cli/src/uninstall_windows.rs` provide an injectable
    HKCU\Environment registry boundary (`RegistryStore`, default `reg.exe`, in-memory test
    double): User PATH marker stripping (raw `%VARS%` and `REG_SZ`/`REG_EXPAND_SZ` kind
    preserved), `HERMES_HOME`/`HERMES_GIT_BASH_PATH` removal, managed `<default-root>/bin`
    launcher sweep (rename-aside fallback) and portable tooling cleanup; full default-mode
    uninstall also sweeps the managed `bin` PATH entry while keep-data keeps it resolvable;
  - `crates/cli/src/gateway_service/runtime.rs` also sweeps user LaunchAgents whose
    `ProgramArguments` run `hermes dashboard`/`hermes serve` (malformed/unrelated plists skipped)
    and system-scope systemd `hermes-gateway*` units matching the selected home
    (`/etc/systemd/system` or `HERMES_SYSTEMD_SYSTEM_DIR`), skipping removal with the sudo warning
    when euid != 0 and running system-scope `systemctl` stop/disable/daemon-reload.
- `crates/cli/src/update_cmd.rs` + `crates/cli/src/update_state_db.rs`:
  - before publish, each home (root + sibling profiles) gets a `VACUUM INTO` state.db emergency
    snapshot (`state.db.pre-update-emergency-<stamp>-<pid>.bak`, owner-only, newest two kept,
    WAL-safe) alongside the existing quick snapshot; `--no-backup` skips both but still runs the
    post-update guard;
  - after publish (apply and repair), each home's `state.db` is integrity-checked; a corrupt DB
    is restored ONLY from this update's own emergency snapshot, after copying the damaged main
    file + sidecars aside (`state.db.replaced-*`), with verify/replace errors reported; a
    locked/unreadable database is treated as indeterminate and left untouched, and a missing
    snapshot never falls back to an older update's snapshot;
  - the update/repair tail runs bounded Windows launcher/PATH repair through the injectable
    registry: stages `bin/hermes.cmd` + `bin/hermes-acp.cmd` pointing at the installed
    executable, verifies both exist, then prepends `<root>/bin` and strips legacy
    `<root>/hermes-agent/bin` + `<root>/hermes-agent/venv/Scripts` User PATH entries while
    preserving value type/raw vars; registry failures warn without failing the update.
- `crates/cli/src/backup_archive.rs` / `crates/cli/src/backup_restore.rs`:
  - `restore_sqlite_file`/`restore_sqlite_bytes` validate the snapshot, copy pages through
    SQLite's online backup API over the destination (preserving inode/WAL state, truncating
    checkpoints), fall back to sidecar-removal + atomic replacement only after a verified copy,
    and re-verify the result; used by full import, quick snapshot restore and the update state-db
    guard, so restoring over a hot WAL never serves old rows;
  - manifestless upstream ZIP names now normalize leading `./` segments and Windows backslash
    separators before prefix/path validation (still rejecting absolute/traversal paths and
    duplicate normalized names) in addition to `.hermes/`/`hermes/` prefix stripping;
  - `hermes import --keep-host` (bounded upstream `backup_keep_host.py`): on the root home keeps
    host-owned `config.yaml` top-level sections (`model`, providers/fallback/auxiliary/nous/auth/
    web/media/dashboard/webapp/cron/session caps) from the destination while merging the
    archive's other keys (comment-preserving editor with rendered fallback), keeps host-owned
    `.env` names (`NOUS_*`, `HERMES_*`, `TOOL_GATEWAY_*`, `API_SERVER_KEY`), merges the
    destination's Nous Portal rows in root `auth.json`, strips Nous rows from profile auth
    files, and synthesizes the host-owned `.env`/`auth.json` when the archive omits them;
    symlinked root config/env/auth are refused before writing.

### Release metadata, version stamps, channels and installer helpers

Upstream references: `hermes_cli/update_channel.py`, `hermes_cli/release_channels.py`,
`hermes_cli/version_info.py`, `scripts/write_install_stamp.py`,
`scripts/verify-bootstrap-version-stamp.py`, `scripts/releases/{semver,versioning,stamping}.py`,
`scripts/bundles/release_artifacts.py`, `scripts/releases/darwin.py`.

- `crates/cli/src/release_metadata.rs` ports release tag/version grammar (`vX.Y.Z`,
  `canary.<UTC>-vX.Y.Z`, `commit.<UTC>-vX.Y.Z`, retired canary shape, `tag_kind`, `tag_core`,
  `release_version`, `published_release_version`), SemVer compare/build-metadata handling,
  `rc.<N>-vX.Y.Z` / `abandoned-` attempt refs and `next_attempt`/`outstanding_attempts`,
  `derive_next_version` (seed `0.21.5`), annotated tag JSON `tag_record` signature stripping,
  channel-protocol validation primitives (`validate_channel_name`, repository/sha256/commit,
  build prefix/artifact key/channel key/`public_base`, `package_versions`, canonical JSON), install
  identity `install_key` (sha16 of canonical root), official-origin git-config detection,
  package/commit-build channel defaults, `update.installs.<sha16>` channel-record persistence via
  `config.yaml` (comment-preserving, malformed `update`/`update.installs` refused), and
  `cargo`/`scripts/releases/stamping.py` external-builder version rewrites
  (`nix/hermes-agent.nix`, `tauri.conf.json`, `Cargo.toml` validation) preserving CRLF/BOM.
- `crates/cli/src/release_metadata.rs` also ports `install-stamp.json` schema-v2 generation and
  reading (payload variants, commit-build/tag pairing, update mechanisms, CI/commit/branch/dirty
  resolution, channel build display identity), version identity resolution (stamp → live git →
  unknown, CalVer release fallback via `describe`/`pyproject.toml`), and bootstrap-stamp
  verification (`schemaVersion`, 40-hex commit, branch, UTC `completedAt`, HEAD/branch/expected
  checks, canonical `install-stamp.json` cross-check) through an injectable `GitRunner`.
- `hermes update --install-id` and `hermes update --set-channel <channel>` are handled before any
  metadata/network access (channel validation failures exit 2; canary/stable switch warnings).
- `hermes release` exposes the script-parity surfaces:
  `version`, `stamp`, `verify-bootstrap`, `stamp-builders`, `next-version`, `git-status`,
  `admission`, and `fleet-status`.
- `crates/cli/src/release_verify.rs` ports bounded release-artifact checks:
  `stamp_matches` provenance (normal/canary/commit/channel-request receiver modes), gzip-JSON DMG
  `.blockmap` chunk-size verification, Squirrel.Mac 1 GiB download limit and ZIP owner-write mode
  check (symlinks skipped), `codesign` verification with TeamIdentifier parsing through an
  injectable command runner, macOS update feed parsing/path references/on-disk SHA-512+size checks,
  and local candidate-manifest receipt verification (safe paths, URL/digest/size, package rows vs
  file receipts, local file digest check).
- `hermes release verify-blockmap|verify-signed|verify-update-zip|verify-stamp|verify-mac-feed|verify-candidate`
  wire those checks; no network or signing keys are required.

### Git/fleet update seams and gateway service parity edges

- `crates/cli/src/update_git.rs` adds an injectable `GitRunner`/`SystemGitRunner` (prompts/lazy
  fetches disabled) and bounded ports of `update_cmd_git.py`/`update_contract.py`: tracking
  refspec, official/fork origin classification and GitHub repo parsing, upstream remote check/add,
  commit-between counts, branch head label, fetch-failure classification, damaged-checkout and
  enclosing-repo probes, orphan rescue ref pruning, detached-HEAD rescue ref creation, parked-branch
  switch assessment (clean/dirty/disabled/unmerged/partial-clone degradation), npm lockfile-churn
  discard, managed `core.autocrlf=true` normalization, and the update admission gate (commit-build,
  sealed steward, managed/legacy install method, `/nix/store`). `hermes update` now evaluates the
  admission gate before reading metadata and exits 2 with the upstream refusal text; JSON output
  includes code/message/remediation.
- `crates/cli/src/update_fleet.rs` ports the host-scoped update-restart obligation record
  (sha16-keyed `host-update-restart-<key>.json` in the gateway lock state dir, legacy unkeyed and
  per-home `fleet_restart_pending` fallback/compatibility, same-SHA re-arm preserving restart
  proof, owner merge, `restarted` stamp, `obligation_fields` `key=value` shape), runtime
  `UpdatePlan`/`RuntimeRecord` JSON round-trip and supervisor/restart-mechanism vocabulary,
  `match_runtime_outcomes` reconciliation (gateway/serve name rules, successor incarnation evidence
  with ambiguity guard, killed/stopped/failed/deferred/restart_pending/external/unaccounted
  outcomes), and a read-only `gateway_state.json` fleet matrix
  (`current`/`stale`/`down`/`unknown`/`restart_pending`, served profiles, pre-restart PID down
  rule). `hermes release fleet-status` exposes the matrix as JSON/human output.
- `crates/cli/src/gateway_service/legacy.rs` ports legacy pre-rename `hermes.service` discovery
  (explicit name allowlist + ExecStart marker guard), installed-scope conflict detection, and
  stop/disable/remove plan/apply with fake-runner tests; `hermes gateway migrate-legacy
  [--dry-run] [--yes] [--json]` removes user-scope units and requires uid 0 for system units
  (non-root leaves them with sudo guidance). `hermes gateway install` warns about detected legacy
  units; `gateway setup` reports user+system scope conflicts.
- `hermes gateway install --force-unit-path` repoints a service definition whose pinned
  `HERMES_HOME` belongs to another install (default remains refuse; uninstall still refuses foreign
  definitions). `--system` operations preflight root for non-dry-run install/uninstall/start/setup
  with upstream-style guidance.

### Backup keep-host messaging-off edge

- `crates/cli/src/backup_messaging_off.rs` ports the bounded `backup_keep_host.messaging_off`
  policy over the port's `PLATFORM_IDS` inventory (excluding inbound `api_server`/`webhook`/
  `msgraph_webhook`/`local`): a bot is considered active when any gateway-read config block enables
  it or no block sets `enabled` and its credential env variables are present; switched-off bots get
  `platforms.<id>.enabled: false` with other `enabled` flags removed and tokens/settings preserved.
  `hermes import --keep-host --messaging-off` rewrites root and archive-carried profile configs,
  synthesizes profile configs for env-only profiles, prints `Messaging switched off: ...` and
  per-home lines, and refuses `--messaging-off` without `--keep-host`.

### Supporting change

- `crates/cli/src/completion.rs` builds clap's command tree on an 8 MiB
  dedicated stack thread because adding the new command variants pushed
  debug-build `Cli::command()` construction over the default 2 MiB test-thread
  stack in `completion::tests::bash_syntax_is_valid`.

## Deterministic tests added

Run with the shared target directory (touch sources first as required):

```sh
find crates -name '*.rs' -exec touch {} +
CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target \
  cargo test -p hermes-cli \
  --test backup_cli --test uninstall_cli --test update_cli \
  --test verify_cli --test security_cli
```

- `crates/cli/tests/backup_cli.rs`: quick snapshot preservation, full backup ZIP
  creation, round-trip restore with SQLite + secret permissions, excluded-tree
  and runtime-state handling, dry-run, interactive abort, manifest tamper/extra
  member/invalid SQLite/traversal/corrupt-archive rejection, rollback when a
  publish fails mid-restore, and default-named retention pruning.
- `crates/cli/tests/uninstall_cli.rs`: full/data/dry-run plans, named-profile
  preservation and `--remove-profiles`, data-only sibling/runtime preservation,
  typed confirmation cancel/confirm, interactive menu, non-Hermes/linked/
  user-home guards, GUI summary/no-GUI, and clap mode conflicts.
- `crates/cli/tests/update_cli.rs`: loopback metadata + artifact server,
  `--check`/`--plan`/`--dry-run`/apply/`--verify`/`--repair`, checksum and size
  mismatch rejection, confirmation cancel, pre-update backup, offline file
  metadata/artifact, channel mismatch, and unsafe target rejection.
- `crates/cli/tests/verify_cli.rs`: detection JSON for Go/Rust, no-recipe and bad
  path codes, manifest save/load precedence, phase execution JSON/human,
  failure codes, phase selection and timeout bounding.
- `crates/cli/tests/security_cli.rs`: loopback OSV batch/detail responses,
  pinned plugin/MCP discovery, severity threshold exits, skip flags, bare
  subcommand default, and network failure exit code.
- `crates/cli/tests/gateway_service_cli.rs`: cross-platform dry-run plan JSON for
  systemd/launchd/Windows/s6 against a pinned fake home, human install/uninstall plans,
  Windows task/launcher paths, s6 dynamic scandir registration, managed-install refusal,
  setup status overlay + recorded decline + `--if-missing` skip, dry-run setup not recording
  consent, and supervised-uninstall refusal.
- `crates/cli/src/gateway_service/{mod,paths,definitions,supervision}.rs` unit tests with a
  fake `CommandRunner` and temporary trees: plan/apply for all backends (including s6
  `start_now=false` down marker and uninstall cleanup), foreign `HERMES_HOME` refusal, required
  command failure abort vs best-effort failure, `service_running` manager queries, managed env
  overlay rendering, s6 static/dynamic supervision separation and warnings, Windows redundant
  autostart check/fix, service-manager detection, and foreign-definition path parsing.
- `crates/config/src/managed.rs`: managed env/marker parsing/opt-outs and service overlay env
  pairs.
- `crates/cli/tests/gateway_logging_cli.rs`: gateway start/stop writes lifecycle + API server
  lines to `gateway.log` (with `gateway.error.log` sidecar) and rotates an over-limit log to
  `.1` on the first append.
- `crates/cli/tests/monitoring_cli.rs` / `monitoring_cmd.rs`: signal endpoint targets, header env
  names only, sanitized resource attributes/instance id, and built-in exporter availability.
- Depth additions:
  - `crates/cli/tests/backup_cli.rs`: manifestless `.hermes/`/`hermes/` prefix
    restore + profile wrappers, `_external/` restore and full backup/restore
    round-trip with outside-home skip, symlink/mode round-trip, backup lock and
    restore reservation contention, and manifestless auth OAuth grant merge.
  - `crates/cli/tests/slash_commands.rs`: `/backup snapshot` list/restore/
    traversal refusal/create/prune.
  - `crates/cli/tests/uninstall_cli.rs`: service plist sweep with fake runner
    log, shell rc/wrapper/XDG/macOS Library cleanup, dry-run preservation,
    keep-data XDG data preservation, `--data` global-cleanup exclusion and
    profile alias wrapper removal.
  - `crates/cli/tests/update_cli.rs`: apply/repair pre-update quick snapshot,
    config version migration and service restart hook; state.db emergency snapshot for root +
    sibling profile, post-update corruption guard wiring (never uses older snapshot);
  - `crates/cli/tests/uninstall_cli.rs`: code checkout + legacy runtime tree removal (keep-data)
    and user bin script preservation, sealed steward refusal (`docker`/`unknown`) with allowed
    `--data`, `--mode` non-interactive compatibility/conflict validation and
    `--desktop-userdata` data-only handling, GUI summary/`--gui` dry-run/removal/keep-data
    userData rules, and dashboard LaunchAgent sweep with fake runner;
  - `crates/cli/tests/backup_cli.rs`: manifestless `./` + backslash prefix normalization and
    traversal refusal, hot-WAL SQLite restore through the backup API, and bounded `--keep-host`
    root config/env/Nous-auth merge + profile Nous stripping + dry-run preservation;
  - unit tests in `windows_env.rs` (percent expansion, User PATH stripping/repair, launcher
    staging, idempotence), `uninstall_windows.rs` (kind preservation, full vs keep-data PATH
    sweeps, env vars, launcher removal, portable dirs), `uninstall_gui.rs` (cross-platform
    paths + artifact preservation), `update_state_db.rs` (WAL-safe emergency snapshot/pruning,
    corrupt guard restore/replaced copy, deferred non-file DB), and
    `gateway_service/runtime.rs` (dashboard plist sweep, system-scope unit euid matching).
  - `crates/cli/tests/release_packaging_cli.rs`: `release version/next-version/verify-candidate`,
    `update --install-id`/`--set-channel` record + invalid-name exit 2, `release stamp` and
    `verify-bootstrap` failure lines, read-only `release git-status`/`admission`, import
    `--messaging-off` root+profile switching and `--keep-host` requirement, gateway
    `--force-unit-path` refusal/repoint dry-run and `gateway migrate-legacy --dry-run --json`.
  - New unit tests in `release_metadata.rs` (tag/version grammar, attempts/outstanding,
    channel validation, install identity/channel config round-trip, stamp build shapes, version
    info stamp/git/CalVer/unknown, bootstrap verification mismatches, external-builder stamping),
    `release_verify.rs` (blockmap, ZIP owner-write, stamp provenance modes, codesign runner,
    feed digest/references, candidate manifest receipts), `update_git.rs` (origin/fork parsing,
    fetch failure classification, parked-branch assessment, detached rescue ref/prune, lockfile/EOL
    cleanup, admission), `update_fleet.rs` (obligation path/arm/fallback/fields, unit/profile
    matching, plan round-trip/reconciliation outcomes, fleet row classification),
    `gateway_service/legacy.rs` (marker-guarded discovery, removal plan/apply, root guard,
    conflict scopes), `backup_messaging_off.rs` (explicit/env activation, comment-preserving
    switching, gateway-holder flags), `gateway_service/mod.rs` (`--force-unit-path` repoint).
  - Unit tests in `backup_archive.rs` (ZIP64 counts, mode/symlink metadata,
    member bounds), `backup_cmd.rs` (lock, oversized snapshot pruning),
    `backup_restore.rs` (quick restore OAuth merge/auth refusal), `gateway_service.rs`,
    `uninstall_cleanup.rs`, and `crates/config/src/oauth_grants.rs`.

Workspace checks run cleanly: `cargo fmt --all`, `cargo clippy --workspace
--all-targets -- -D warnings`, and `cargo test --workspace`.

### Depth 3 operational slice (restore safety, setup consent/repair, uninstall cleanup, verify evidence)

- **Backup/restore**:
  - `crates/cli/src/backup_holders.rs` (new) ports the Linux `/proc/<pid>/fd`
    foreign database-holder scan (excluding self; matching `(deleted)` inodes and
    `-wal`/`-shm` sidecars; injectable `proc_root` for deterministic tests). Full
    `hermes import` refuses before any write when an archived SQLite database's
    destination path or sidecars are held by another process (including a
    deleted-but-still-open generation), naming the PIDs; `restore_quick_snapshot`
    preflights the same holders before touching files.
  - `crates/cli/src/backup_cmd.rs` excludes host-managed root trees
    (`portal-recovery/`, `lost+found/` only at the Hermes root), root/profile
    `SECRET_CACHE_FILES`, gateway sockets, provider-plugin snapshots, bridge logs,
    cron ticker files and root-only backup/cache rules; `import_skipped` also skips
    host-managed root trees and PM runtime roots (`installs/`, `tools/`, `cache/`)
    at each profile home root. `keep_host_skips` is applied only under `--keep-host`
    so normal imports keep upstream restoration behavior.
  - `crates/cli/src/backup_restore.rs` implements bounded `--keep-host` replace/delete
    semantics: destination files absent from the archive are removed in the root
    and in archive-carried profiles while destination-only profiles, logs, runtime
    state, databases, `workspace/`/`home/`, non-Hermes root dotfiles, host-owned root
    config/env/auth and profile auth stores are preserved; if the archive omits root
    `config.yaml`/`.env`/`auth.json` or an archive-carried profile's `auth.json`,
    only the destination's host-owned config sections/env names/Nous rows are kept.
    Symlinked root config/env/auth and linked folders are refused before any write.
  - Keep-host imports create an undo point (`backups/pre-transfer-<timestamp>-<rand>.zip`
    with `.keep-host-profiles.json` and existing `_external/` targets), print
    `Undo point: ...`, reuse an unfinished `.transfer-unfinished` marker on retry,
    prune old undo points to three, and keep the marker/guidance on partial failure.
    Restoring an undo point removes profiles the transfer brought under the released
    reservation, writes `profiles/.deleted/<name>` tombstones (`incomplete\n` during
    removal, then `deleted\n`), and reports `Removed profile <name> (the transfer
    brought it).`; `--messaging-off` switches off bots from archive-carried/root
    configs using archive `.env` tokens (host env only for host-only absent configs),
    synthesizes off configs for env-only carried profiles, and preserves tokens.
  - Full restore rollback covers files/symlinks/SQLite sidecars published before a
    failure; quick snapshot restore now journals prior files and rolls them back when
    a later write/refusal fails.
  - `crates/cli/src/gateway_service/runtime.rs` exposes
    `revive_gateway_after_restore` / `start_gateway_services_for_state_with_home`:
    after a non-dry-run import restarts installed matching launchd/systemd gateway
    definitions through the injectable service runner when no live gateway PID owns
    the profile, printing `Gateway did not start again: ...` guidance on failure.
- **Gateway setup/repair**:
  - `crates/cli/src/gateway_service/cli.rs` adds `SetupConsole` with a production
    stdin/stdout implementation and injectable test console, asks upstream
    `SERVICE_INSTALL_QUESTION` when `gateway setup` runs on a TTY with no recorded
    choice, records `gateway.service_install_choice` (`install`/`decline`) and
    honours saved choices; non-TTY behavior stays status-only.
  - `crates/cli/src/gateway_service/mod.rs` adds `definition_is_current`,
    `plan_refresh` (stale systemd/launchd/Windows/s6 definitions produce explicit
    write+reload repair plans, refusing foreign pinned homes), prepends refresh steps
    in `plan_start`, and prints `↻ Repairing outdated ...` during non-forced installs.
    `gateway setup` status reports `Outdated: yes/no`.
  - Windows install plans fall back to the Startup-folder launcher
    (`plan_windows_startup_fallback`) when `schtasks` fails with localized
    access-denied/timed-out output, with UAC guidance and JSON `fallback_from`.
- **Uninstall cleanup**:
  - `crates/cli/src/uninstall_cleanup.rs` `remove_path_force` retries permission
    failures after clearing read-only bits recursively, unlinks symlinks without
    touching targets, and removes Windows directory reparse points/junctions without
    traversing them; used by home/code/GUI removal.
  - `crates/cli/src/uninstall_gui.rs` refreshes Linux desktop menu caches after a
    `.desktop` entry removal through an injectable `CommandRunner`
    (`update-desktop-database`, `kbuildsycoca6`/`5` best effort), and GUI removal
    paths print UAC/administrator guidance for Windows failures and the
    package-manager hint for Linux packages.
- **Verify**:
  - `crates/cli/src/verify_cmd.rs` merges `detect_project_facts(root).verify_commands`
    into detected recipes as a de-duplicated test-command union (never into saved
    manifests); `hermes verify` records full/targeted/failed runs in the
    `verification_evidence.db` ledger with phase/start tails; readiness probes accept
    any valid HTTP status line (`100..=599`, including 4xx/5xx) and reject malformed
    non-HTTP replies.
- Tests: `backup_cli.rs` adds host-managed/secret/runtime exclusion + import checks,
  keep-host stale profile pruning/root env reduction, archive-env messaging-off,
  linked-folder refusal and undo/profile-removal/tombstone round-trip;
  `backup_holders.rs`/`backup_restore.rs` add fake-`/proc` deleted-holder refusal for
  full and quick restores and quick-restore write rollback;
  `gateway_service/{mod,cli}.rs` cover refresh/repair plans, TTY consent install/decline,
  saved-choice auto-install, non-TTY status and Windows UAC Startup fallback;
  `uninstall_cleanup.rs`/`uninstall_gui.rs` cover read-only/symlink removal and
  injected Linux menu-cache refresh; `verify_cmd.rs`/`verify_cli.rs` cover facts merge,
  manifest precedence, readiness HTTP-error/malformed handling and ledger full/failed
  scopes.

## Known gaps / not ported yet

- **Gateway service management**: `gateway setup` is a bounded status/consent/install
  flow, not the full platform setup wizard (no per-platform messaging setup
  generation); systemd linger auto-enable, legacy unit auto-removal during install
  (install now only warns; `migrate-legacy` removes them), launchd osascript Local
  Network wrapper and deferred reload helpers, full Windows UAC `ShellExecute`
  elevated handoff (access-denied falls back to the Startup-folder plan with
  guidance, not an interactive elevation prompt), and legacy launcher pruning are
  not ported; s6 registration uses a direct plan/apply instead of root-owned
  staging/skeleton seeding and does not dispatch existing `gateway start|stop|restart`
  through s6 (pid-file lifecycle behavior is preserved); `gateway setup` consent does
  not implement the full wizard's platform loop or start-now/start-on-login prompts.
  `gateway status` still reports the manual pid-file gateway; installed-service
  status is shown by `gateway setup`. `--system` preflight checks uid only (no
  `/etc` writability probe), and dry-run still plans without root.
- **Backup/restore**: memory-provider `_external/` paths are discovered from
  declarative plugin manifests, `memory.<provider>` config values and the
  `~/.<provider>` convention rather than executing Python `backup_paths()`;
  plugin-declared single-use OAuth refresh providers beyond the four built-ins
  are not merged; archives are still built/decoded in memory (bounded to 250k
  members, 8 GiB/member, 16 GiB expanded); foreign/deleted DB holder detection is
  a Linux `/proc` scan (non-Linux returns unknown; no cross-platform store-admin
  holder scan or runtime-epoch floor), and full/quick restore still relies on the
  profile `gateway.lock` reservation rather than the storage backend's store-admin
  epoch/restore hooks; s6 gateway pause/drain (`pause-for-update` control socket +
  run-once slot) around restore is not ported; restore does not collect full
  host-watch/socket runtime state; gateway revive only starts already-installed
  matching service definitions (it does not install a new service or revive s6
  slots); keep-host messaging-off synth/test coverage is bounded to the port's
  platform inventory and does not implement the dashboard undo action protocol
  beyond the upstream `Undo point:`/`Messaging switched off:` lines.
- **Uninstall**: code checkout removal only targets explicit
  `HERMES_INSTALL_ROOT` or `<state-root>/hermes-agent` (no auto-detection of an
  arbitrary running checkout or Python venv/store layout); legacy runtime trees
  only match `node/` and `bin/uv(.exe)`; Windows cleanup covers HKCU User PATH,
  `HERMES_HOME`/`HERMES_GIT_BASH_PATH`, managed `bin` launchers,
  `git/node/gateway-service` tooling, read-only clearing and junction/symlink-safe
  removal, and prints UAC guidance on GUI failures, but does not launch an elevated
  helper or handle Windows ACL ownership; launchd dashboard/serve sweep is limited
  to the user's LaunchAgents (system `/Library/LaunchAgents`/`LaunchDaemons` not
  swept), system-scope systemd units need euid 0; Linux desktop cleanup refreshes
  `update-desktop-database`/`kbuildsycoca6|5` and advises package-manager removal
  best-effort through an injectable runner, but does not clean desktop package
  caches; Python `--mode` compatibility is the CLI flag mapping only (no Python
  `-m hermes_cli.uninstall` interpreter), shell rc cleanup remains textual, and
  default root `--full --yes` preserves `profiles/` unless `--remove-profiles`
  is explicit.
- **Update/repair**: not a full git source checkout/fleet updater; bounded git
  plumbing (`update_git.rs`) and fleet obligation/reconciliation/matrix
  (`update_fleet.rs`) seams exist with injectable runners, admission refusals and read-only
  `release git-status/fleet-status`, but no automatic git pull/checkout/stash/fork sync/fleet
  restart drain loop; pre-update hook is
  quick snapshots + `VACUUM INTO` state.db emergency snapshots only (no full
  pre-update ZIP mode), sibling snapshots are best-effort; config migration hook
  runs the non-interactive migration without interactive required-key/new-option
  prompts or receipts/owed-step tracking; service restart hook only targets
  discovered launchd/systemd-user artifacts (a manual pid-file gateway only gets
  a restart recommendation); state.db post-update guard covers root + sibling
  profiles and restores only this update's snapshot but treats locked/unreadable
  as indeterminate by message classification and has no session-recovery salvage
  command; Windows repair stages `.cmd` launchers + User PATH but has no
  store-python EXE trampoline/venv-bound launcher detection, legacy checkout-bin
  re-staging or historical updater takeover; no git stash/branch/fleet
  verification; metadata schema is this port's injectable contract
  (version/channel/artifacts with sha256/size), not upstream's
  release-channel/git protocol; release tag/channel validation helpers and
  `update.installs` channel records exist, but source-channel resolution/R2
  channel reader/git release pinning are not ported; SHA-256 only (no
  cryptographic signature verification beyond mac `codesign` verification
  helper); default install directory is the current executable's parent.
  Release artifact verification helpers cover blockmap/ZIP owner-write/codesign/
  mac feed/stamp provenance/local candidate manifest receipts, but not full
  candidate assembly/publishing, Windows MSIX bundle/AppInstaller parsing,
  Termux deb extraction, R2 uploads or channel alias state.
- **Verify**: `detect_project_facts` command merging and the verification-evidence
  ledger are ported for `hermes verify`, but readiness polling is still a bounded
  IPv4 loopback HTTP probe (no IPv6/TLS/custom headers); no streaming phase output;
  start teardown relies on Unix process-group kill (Windows `taskkill` tree kill,
  direct child fallback elsewhere); compose guard only probes `docker compose ps`.
- **Security**: no Python venv scan (`--skip-venv` is accepted as a no-op for
  the standalone binary); vulnerability detail lookups are sequential rather
  than parallel; `pyproject.toml` pin extraction is a bounded textual heuristic;
  OSV endpoints are overridden through `HERMES_OSV_BATCH_URL`/
  `HERMES_OSV_VULN_URL` for testing rather than upstream configuration.
- **Inspected but out of this slice**: `hermes_cli/vault.py` / `secrets_cli.py`
  / external secret managers (keychain/crypto dependencies), `hermes_cli/
  migrate.py` agent-import flows (`migrate xai` is unchanged, `migrate relay` is ported, and
  bounded OpenClaw/Claude Code/Codex/Cursor/Grok Bot/OpenBot importers live in
  `crates/cli/src/migrate_agent.rs`; see `docs/parity/PROFILE_TRANSFER_AGENT_IMPORT_PARITY.md`),
  `doctor` / `status` / `config` / `profile` commands (already ported in prior
  slices and preserved, except the new s6/Windows supervision checks), and
  `hermes_cli/security.py`/`secrets.py` are not
  present as top-level files at the pinned revision (only subcommand parsers
  and the modules noted above).

### Release tooling, docs metadata, evals and batch/trajectory compression (depth 2)

See [`RELEASE_EVALS_BATCH_PARITY.md`](RELEASE_EVALS_BATCH_PARITY.md) for the deterministic port of
batch runner/toolset distributions, trajectory compression, eval fixture/scoring/report/receipt
edges, strict candidate validation/assembly/transition/checksum/provenance and Windows AppInstaller
packaging, llms/docs link/downloads page generation, installer/launch helpers and their
differential harness cases. The live agent/model, tokenizer/provider, R2 upload and live installer
stages remain gaps listed there.
