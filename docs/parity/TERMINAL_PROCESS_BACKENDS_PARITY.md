# Terminal backends, scope, persistent shell and process registry depth

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`tools/terminal_tool*.py`, `tools/process_manage_tool.py`, `tools/process_registry*.py`,
`tools/tool_backend_helpers.py`, `tools/terminal_scope.py`, `tools/terminal_hints.py`,
`tools/environments/*`, `tools/file_tools_paths.py`, `terminal_backends/*` (config/backends/
terminal_scope/ssh/modal/daytona/vercel_sandbox/environment/environment_output/
environment_session_env/process_registry*), plus the terminal/process/environment tests.

This slice is a bounded, coherent extension. Existing local, Docker and PTY foreground/background
behavior, approval/guard semantics and the process_manage protocol are preserved. No external
vendor SDK is bundled, no `unsafe` is used, and no `PORT_SPEC` was edited.

## Implemented

### Terminal scope and backend configuration

- **Per-profile policy scope** (`crates/config/src/terminal_scope.rs`): `TerminalScope`
  (`Policy`/`Refusal`), thread-local bind/reset tokens, `terminal_env_with`/`terminal_env`,
  `enforce_no_refusal`, complete `build_profile_terminal_scope` projection
  (`DEFAULT_CONFIG` defaults <- profile `.env` `TERMINAL_*` <- optional `env_overlay` <-
  profile `config.yaml` `terminal:`), JSON serialization for list/dict config values,
  `docker_image` pin provenance, refusal on unreadable/unparseable profile config, and
  profile isolation (bound scope never falls through to ambient env). `Terminal::backend`
  fails closed under a refusal scope and parses effective config from the active policy.
- **Terminal settings** (`crates/config/src/terminal.rs`): added SSH (`ssh_host`, `ssh_user`,
  `ssh_port`, `ssh_key`, `ssh_persistent`), cloud (`modal_mode`, `modal_image`,
  `daytona_image`, `vercel_runtime`, `vercel_image`), shell (`persistent_shell`,
  `local_persistent`, `shell_init_files`, `auto_source_bashrc`), `degraded_mode`, `temp_dir`,
  `env_passthrough` and their YAML/env bridge keys with defaults matching the typed schema.
- **Requirement checks** (`crates/exec/src/requirements.rs`): injectable `RequirementProbe` +
  `HostProbe`; Modal mode selection (`coerce_modal_mode`/`resolve_modal_backend_state`, direct/managed
  availability, missing credentials/SDK diagnostics), SSH host/user precheck, Vercel runtime ->
  disk -> SDK -> auth ordering (OIDC or token/project/team tuple, together/partial messages),
  Daytona API key/SDK check, Docker delegated to the existing checker, unknown backend error.
- **SSH backend** (`crates/exec/src/remote/ssh.rs`): command-argument shaping matching upstream
  (`ControlPath`/`ControlMaster=auto`/`ControlPersist=300`, BatchMode, StrictHostKeyChecking,
  ConnectTimeout, SendEnv names, port/key flags, short deterministic socket path), SSH cwd
  coercion (`coerce_ssh_remote_cwd`), spawn-per-call remote bash execution with timeout/group
  cleanup and stdin/stdout streaming, background spawn/signal, connection probe, scp argument
  shaping, optional binary overrides (`SshConfig::ssh_binary`/`scp_binary`, `HERMES_SSH_BINARY`/
  `HERMES_SCP_BINARY`).
- **Cloud backend abstractions** (`crates/exec/src/remote/{mod,modal,daytona,vercel,snapshots}.rs`):
  `SandboxRunner` trait (`execute`, `spawn`, `signal`, `snapshot`, `stop`),
  `UnavailableRunner` requirement error default, `SandboxBackend` request/cwd/spill/lifecycle
  adapter, `SnapshotStore` for `modal_snapshots.json` (namespaced `direct:<task>` over legacy key,
  conditional delete) and `vercel_sandbox_snapshots.json` (round-trip/conditional delete);
  Modal/Daytona/Vercel config types and defaults (`/root`, `/home/daytona`, `/vercel/sandbox`,
  Daytona 10 GB disk cap, Vercel runtime-vs-image rule).
- **Backend selection seam** (`crates/exec/src/backend.rs`): `build_configured_backend` maps
  `TerminalConfig` + optional injected `SandboxRunner` to local/SSH/cloud backends, `resolve`
  registers all upstream backend names, `check_requirements_with`/`check_requirements_configured`;
  `Terminal::use_backend_runner` injects fake/sandbox runners; `Terminal::recover_background_processes`
  exposes checkpoint recovery.
- **CLI diagnostics**: `hermes doctor` now reports the configured backend and requirement error
  instead of claiming non-local backends are "not ported"; `hermes tools terminal` prints the
  backend settings and requirement status.

### Persistent shell state and output spill files

- **Shell snapshots** (`crates/exec/src/shell_state.rs`): login-shell bootstrap capturing
  `export -p` (excluding per-session `HERMES_SESSION_*`, RPC, delegated/cron and attribution
  vars), user functions and aliases into a private snapshot; per-command wrapper sources the
  snapshot, `cd`s (with optional nearest-ancestor fallback), evals the command while capturing
  `PIPESTATUS`, re-dumps env unless `persistent_shell=false`, and emits cwd/pipe control lines;
  `parse_output`/`parse_cwd_fallback` strip and decode markers.
- **Terminal integration** (`crates/tools/src/terminal.rs`): lazy snapshot bootstrap per backend
  key, session cwd tracking from cwd markers, `cwd` echo only when the local session cwd changed
  and never for a transient `workdir`, workdir validation against canonical workspace, shell
  startup fallback to stateless execution on bootstrap failure, snapshot cleanup on drop.
- **Spill files** (`crates/exec/src/capture.rs`, `crates/tools/src/terminal.rs`):
  `Collector::with_spill` lazily opens a private spill file on first overflow, backfills the
  stream from byte 0, caps at 5,000,000 chars with an explicit marker, `prune_spills` removes
  `out-*.log` older than 7 days; `CommandSpec.spill_path`/`RawOutcome.full_output_path` thread
  the path through local, Docker, SSH and sandbox runners; terminal finalizes by stripping ANSI,
  redacting the spill file atomically (0600) and attaching `output_total_chars`,
  `full_output_path`, `truncation_note` (`search_files`/`read_file` hint) only on overflow.
- **Failure hints** (`crates/tools/src/terminal/hints.rs`): pure upstream `terminal_hints`
  port: first-match output hints (gh JSON field, git conflict, missing python/pip/command,
  ModuleNotFound, already exists, rate limit, permission), exit 124/126 hints, wrapper `cd`
  failure detection (including localized/Windows-prefix shapes), and advisory masked-success
  warnings for passthrough pipelines / `|| echo` fallbacks gated on failure indicators and
  read-only command heads; wired into the foreground result as `hint`.

### Process registry depth and process_manage

- **Notifications/watch patterns** (`crates/exec/src/registry.rs`): `SpawnOptions` adds
  `watch_patterns`, `heartbeat_seconds`, `persist_on_release`; line-oriented watch matching
  with 15s per-process cooldown, strike windows (3) and lifetime cap (8) disabling watching and
  promoting to `notify_on_complete`, `watch_disabled` summaries, global 15-events/10s breaker
  with 30s cooldown and tripped/released summaries, redacted `watch_match` events.
- **Heartbeats**: 60s floor (`arm_heartbeat`/spawn option), delta-only output, quiet ticks
  skipped, monotonic `seq`/`interval`/`elapsed`, stops at exit, completion still emitted;
  deterministic `heartbeat_tick`/`tick` seams (no background thread required for tests/hosts).
- **Persist on release**: lifecycle kill sources (`kill_all`, `gateway_turn_timeout`,
  `agent_close`) skip `persist_on_release` jobs; explicit `kill` (`process.kill`) still reaches
  them; root drop kills non-persisted jobs and retains persisted entries in the checkpoint;
  `Registry::release()` exposed.
- **Crash recovery / `processes.json`**: atomic redacted checkpoint (profile `.lock` file via
  config `FileLock`, 0600 temp file) of running processes; `recover_from_checkpoint` adopts
  live host PIDs only when the start-time fingerprint matches (skips gone/reused/non-host
  entries without signalling strangers), restores owner/command/cwd/notify/watch/heartbeat/
  persist fields, reports detached sessions with the recovery note, refreshes liveness and
  prunes disappeared entries without inventing an exit, rewrites the checkpoint with only
  adopted sessions, and kills verified detached PIDs through the injected backend. Gateway
  `GatewayState` and `AgentTurnRunner` bind the profile checkpoint and recover on start.
- **Process manage**: `poll(acknowledge=true)` consumes completion notices while plain `poll`
  stays read-only; `list` exposes `watch_patterns`/`watch_hit`, `notify_on_complete`,
  `persist_on_release`, `detached`, exit metadata; all existing actions (`list/poll/log/wait/
  kill/write/submit/close/resize/handoff`) and PTY/stdin semantics are preserved.

## Deterministic tests

All new tests avoid wall-clock sleeps for correctness; fake clocks/probes/backends/runners and
scripted POSIX CLIs gate platform-specific scripts under Unix.

- `crates/config/src/terminal_scope.rs`: ambient vs bound scope isolation, refusal fail-closed,
  complete profile policy, defaults not leaking across profiles, overlay precedence, malformed
  config refusal, nested install/reset.
- `crates/config/src/terminal.rs`: remote/shell config YAML and env backfill.
- `crates/exec/src/requirements.rs`: Modal mode matrix/direct/managed/credentials/SDK, Vercel
  runtime/disk/SDK/auth (OIDC + token tuple), SSH host/user, Daytona key/runner, unknown.
- `crates/exec/src/remote/{mod,modal,daytona,vercel,snapshots,ssh}.rs`: sandbox runner routing
  + snapshot store + unavailable runner, snapshot/name/delete rules, config defaults/rules,
  SSH argument shaping/cwd coercion/fake-CLI execution/missing binary.
- `crates/exec/src/capture.rs`: lazy spill/backfill/cap/prune.
- `crates/exec/src/shell_state.rs`: quoting, marker parsing, bootstrap/wrapper/cwd/exports,
  `persist_env=false`, per-session variable exclusion.
- `crates/exec/src/registry.rs` (`depth_tests`): fake backend + manual clock + fake probe for
  watch redaction/rate limiting/lifetime, global breaker trip/release, heartbeat deltas/quiet
  ticks/exit, persist-on-release lifecycle vs explicit kill, checkpoint redaction/recovery/
  dead+reused+sandbox skip/gone pruning, detached kill, acknowledged poll.
- `crates/tools/src/terminal/hints.rs`: hint precedence/patterns/scan window/wrapper cd/masked
  success shapes.
- `crates/tools/tests/terminal.rs`: persistent shell cwd/exports/cwd echo/workdir isolation,
  `local_persistent=false`, foreground spill metadata/redaction/small-output omission, refusal
  scope, injected cloud runner + request routing, unconfigured SSH degraded requirement result.
- `crates/tools/src/terminal/process.rs`, `crates/cli/tests/{terminal,doctor_cli}.rs`,
  `crates/cli/src/tools_cmd.rs`: existing terminal/process behavior preserved; doctor diagnostic
  and `tools terminal` summary covered.

## Parity notes and documented gaps

- **Cloud SDK adapters**: Modal/Daytona/Vercel ship injectable `SandboxRunner` seams and
  requirement/config/snapshot logic only. No vendor SDK/CLI adapter is bundled and no real remote
  sandbox was exercised; `resolve` defaults to an explicit unavailable runner until a host injects
  a runner. File sync (`FileSyncManager`, tar/scp/base64 sync-back), Modal client caching/flights,
  Daytona resume/list/start, Vercel retry/wait-for-running and remote sudo askpass are not ported.
- **SSH fidelity**: the CLI shape, ControlMaster socket naming and cwd coercion are ported, but
  socket-directory ownership/permission hardening (`$XDG_RUNTIME_DIR`/uid/fallback mkdtemp),
  ControlMaster exit cleanup, scp/tar sync-back and remote home detection/profile snapshot sync
  are simplified or absent. `map_cwd` still coerces the host workspace path rather than reading
  `terminal.cwd` for every remote workdir.
- **Terminal policy/managed scope**: `terminal_scope` covers defaults, profile `.env`, launch
  overlay and profile config; administrator-managed terminal overlay, deferred policies and
  gateway per-turn scope installation are not wired (Terminal reads the profile directly unless
  a scope is explicitly bound). `degraded_mode=fail` is not yet distinguished from the default
  warn degraded envelope. `auto_source_bashrc`/`shell_init_files` parsing exists but is not
  consumed by the bootstrap script yet.
- **Shell state**: bash-specific snapshot wrapper; secret exports are protected by file mode
  0600 but upstream's in-memory secret fd handoff (keep credentials out of the snapshot file
  entirely) and per-task delegation shell-state chains are not ported. Only the local backend
  updates the durable session cwd; remote/container cwd observation is reported but not fed back
  into host path mapping. Pipeline status is parsed but not surfaced in the result/verification
  evidence. Local backend remains Unix-only.
- **Spill**: foreground spill is wired through local/Docker/SSH/sandbox `run`; background process
  output logs/worker log handoff and retained completed result receipts
  (`logs/process-results`, 7-day/64-cap) are not ported. Spill redaction runs at finalize (raw
  spill exists briefly with 0600 permissions), matching upstream's post-write redaction pass.
- **Process registry/notifications**: completion/watch/heartbeat notices are queued in the shared
  `NoticeLifecycle` and rendered/redacted, but the CLI/gateway turn-admission and drain loop is
  still not wired, so the terminal tool keeps its existing "async unsupported" envelope for
  `notify`/`heartbeat` while still spawning with the requested registry options; explicit
  consumers can drain notifications. `persist_on_release` is accepted by terminal background
  spawns. Wait/poll auto-promotion (`terminal.process_wait_auto_notify`), subagent handoff,
  watcher routing fields, systemd scopes/owner-death supervision, worker output-log adoption,
  foreign checkpoint handoffs across profiles and the background heartbeat thread/timer are not
  ported (tests/hosts drive `tick`/`heartbeat_tick` deterministically).
- **Cross-platform**: POSIX shell/SSH/fake-CLI tests are gated `cfg(unix)`; local PTY/shell
  execution remains Unix-only as before. Registry fakes, requirement probes, config scope,
  snapshots and hint logic are platform-neutral.

## Added / moved / deleted files

Added:
- `crates/config/src/terminal_scope.rs`
- `crates/exec/src/remote/mod.rs`, `remote/ssh.rs`, `remote/modal.rs`, `remote/daytona.rs`,
  `remote/vercel.rs`, `remote/snapshots.rs`
- `crates/exec/src/requirements.rs`
- `crates/exec/src/shell_state.rs`
- `crates/tools/src/terminal/hints.rs`
- `crates/tools/tests/terminal.rs`
- `docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`

Modified (central edits kept narrow): `crates/config/src/{lib,terminal}.rs`,
`crates/exec/src/{lib,backend,capture,docker,local,registry}.rs`,
`crates/tools/src/terminal.rs`, `crates/tools/src/terminal/{background,process}.rs`,
`crates/tools/src/{dispatcher,registry}.rs` (boxed `Tool::Terminal` variant),
`crates/cli/src/{doctor_cmd,tools_cmd}.rs`, `crates/cli/Cargo.toml`, `Cargo.lock`,
`crates/cli/tests/doctor_cli.rs`, `crates/gateway/src/api_server/mod.rs`,
`docs/parity/AGENT_OBSERVABILITY_PARITY.md`.

Moved/deleted: none.
