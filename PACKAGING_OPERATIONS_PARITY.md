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

Workspace checks run cleanly: `cargo fmt --all`, `cargo clippy --workspace
--all-targets -- -D warnings`, and `cargo test --workspace`.

## Known gaps / not ported yet

- **Backup/restore**: manifestless upstream ZIPs and ZIPs wrapped in a common
  `.hermes/`/`hermes/` directory prefix are rejected; no memory-provider
  `_external/` home paths; no `/backup snapshot` slash-command restore for
  quick snapshots; archives are built in memory and limited to non-ZIP64
  (<65535 entries, <4 GiB per member); no cross-process `.backup.lock`; empty
  directories and symlinks are not archived; file mode bits from the source are
  not stored in the manifest; restore uses atomic file replacement rather than
  SQLite page-copy with foreign-holder scans, does not coordinate gateway/
  runtime ownership, does not merge live single-use OAuth grants into
  `auth.json`, does not restore profile wrappers/aliases or revive gateway
  services, and does not implement `--keep-host` or deleted-holder checks.
- **Uninstall**: no code checkout, wrapper script, PATH/shell-rc, Windows
  registry/launcher, node symlink, macOS launchd/cache, XDG cache, desktop GUI
  userData, gateway/systemd service or legacy runtime cleanup; `--gui` reports
  no GUI because those artifacts are not ported; sealed-steward detection and
  the Python `--mode` entrypoint are not ported; the typed confirmation menu is
  simplified; default root `--full --yes` preserves `profiles/` unless
  `--remove-profiles` is explicit (upstream interactive prompts separately).
- **Update/repair**: not a git source checkout/fleet updater; no pre-update
  quick snapshot/full ZIP hook, config migration prompts, stash/branch logic,
  service restarts or multi-profile fleet verification; metadata schema is this
  port's injectable contract (version/channel/artifacts with sha256/size), not
  upstream's release-channel/git protocol; SHA-256 only (no signature
  verification); default install directory is the current executable's parent;
  `_install_repair.py` Windows launcher/PATH repair and `_update_takeover.py`
  historical updater handoff are not ported; Windows venv-holder guards are not
  applicable/ported.
- **Verify**: no `detect_project_facts` command merge; no verification-evidence
  ledger; readiness poll is a minimal IPv4 HTTP probe; no streaming phase output;
  start teardown relies on Unix process-group kill (direct child fallback on
  other platforms); compose guard only probes `docker compose ps`.
- **Security**: no Python venv scan (`--skip-venv` is accepted as a no-op for
  the standalone binary); vulnerability detail lookups are sequential rather
  than parallel; `pyproject.toml` pin extraction is a bounded textual heuristic;
  OSV endpoints are overridden through `HERMES_OSV_BATCH_URL`/
  `HERMES_OSV_VULN_URL` for testing rather than upstream configuration.
- **Inspected but out of this slice**: `hermes_cli/vault.py` / `secrets_cli.py`
  / external secret managers (keychain/crypto dependencies), `hermes_cli/
  migrate.py` agent-import flows (only `migrate xai` exists, unchanged),
  `doctor` / `status` / `config` / `profile` commands (already ported in prior
  slices and preserved), and `hermes_cli/security.py`/`secrets.py` are not
  present as top-level files at the pinned revision (only subcommand parsers
  and the modules noted above).
