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

### Extension: SSH control-dir hardening, sandbox lifecycle seams, shell init and diagnostics

- **SSH control directory and cleanup** (`crates/exec/src/remote/ssh.rs`): per-user
  ControlMaster directory resolution mirroring `_open_control_dir` — private owned
  `$XDG_RUNTIME_DIR/hermes-ssh` first, then per-uid `hermes-ssh-<uid>` dirs in short temp roots
  (skipping squatted/non-private names and paths that would exceed the macOS 103-byte
  `sun_path` budget including OpenSSH's 17-byte suffix), with an instance-owned private fallback
  directory; directory is created lazily and 0700. Cleanup closes the plain socket and every
  `SendEnv` sibling via `ssh -o ControlPath=<sock> -O exit user@host` (bounded 5s, errors
  ignored), removes the socket files, and drops an owned fallback dir. `probe_connection` emits
  the dedicated timeout reason/retry hint; requirement checks now also verify `ssh` and `scp`
  binaries through the injectable probe. `ssh_persistent` is derived from
  `terminal.persistent_shell` unless explicitly configured (`terminal.ssh_persistent` /
  `TERMINAL_SSH_PERSISTENT`), and the SSH shell wrapper honors it.
- **Cloud sandbox lifecycle seams** (`crates/exec/src/remote/{mod,modal,daytona,vercel}.rs`):
  `SandboxRunner::prepare(SandboxPrepare)` is an injectable one-time create/resume/restore seam;
  `SandboxBackend` sends backend/task/cwd/image/runtime/resources/persistence and an optional
  snapshot id before the first run/spawn, retries a failed persistent snapshot restore once with
  a fresh sandbox while deleting only that stale snapshot id, migrates a successful legacy Modal
  key to `direct:<task>`, and skips restore/snapshot storage for non-persistent and self-managed
  (Daytona) sandboxes. Daytona no longer writes Vercel snapshot files and gains
  resource-cap/label/home-cwd helpers matching upstream (`shaped_resources`, `sandbox_name`,
  `resolve_remote_home_cwd`). Vercel gains deterministic transient-error classification
  (`408/425/429/500/502/503/504`, transport, RateLimit/ServerError names) and an injected-backoff
  retry helper (`retry_transient`, attempts=3) with no built-in sleeps.
- **Requirement reports and doctor/tools surfacing**
  (`crates/exec/src/requirements.rs`, `crates/exec/src/backend.rs`,
  `crates/cli/src/{doctor_cmd,tools_cmd}.rs`): `RequirementReport` combines the availability
  verdict with plain-language reason/hint and non-secret selection details (SSH target/key/client,
  Modal direct/managed selected mode + credential/SDK state, Daytona key/SDK state, Vercel
  auth/runtime/SDK state, Docker CLI/image). `hermes doctor` prints the hint and detail lines
  without changing its issue count, and `hermes tools terminal` prints details plus `Hint:` on
  failure.
- **Local shell init, temp dir and pipeline evidence**
  (`crates/exec/src/shell_state.rs`, `crates/tools/src/terminal.rs`): `resolve_shell_init_files`
  expands `~`/`$VAR`, drops missing files, respects explicit `terminal.shell_init_files` over
  `auto_source_bashrc`, and auto-sources `~/.profile`, `~/.bash_profile`, `~/.bashrc` in order on
  Unix; the (single-quote-safe, guarded) prelude runs before the snapshot bootstrap so init
  exports/PATH are captured. `resolve_terminal_temp_dir` honors an existing absolute
  `terminal.temp_dir`, otherwise uses the profile's private `cache/terminal` storage for local
  sessions and `/tmp` for remote backends (snapshot cleanup on drop unchanged).
  Multi-segment wrapped pipelines surface `pipeline_status` in the result JSON; single commands
  omit it. Spill collection remains symlink-refusing, 0600 and 5,000,000-char capped across
  local, SSH and sandbox runners.

### Extension: Profile file sync, SSH options/cwd, durable session cwd and startup requirement notice

- **Profile files for remote backends** (`crates/exec/src/remote/profile_sync.rs`):
  `profile_sync_plan` enumerates profile `skills/` (pruning `EXCLUDED_SKILL_DIRS`, skipping
  symlinks), generated cache/staging dirs (`cache/{documents,images,audio,videos,screenshots,web,
  delegation,spillover,pruned,generated}`, `images`, `attachments`, `composer-pastes`, legacy
  directory fallback, 24h cutoff for `cache/generated`) and `terminal.credential_files` entries.
  Credential paths reject absolute/traversal/symlink escapes, duplicate master credential stores
  (`.env`, `auth.json`, `.anthropic_oauth.json`, `mcp-tokens/`, `cache/bws_cache.json`, etc.) and
  keep the root `google_token.json`/`google_client_secret.json` carve-out; credential host paths
  are upload-only during sync-back. `SshBackend::with_profile_sync` lazily detects the remote
  home, creates `~/.hermes`, attaches a rate-limited `FileSyncManager`, and syncs before commands
  and back on cleanup; `build_configured_backend` wires it for SSH and every cloud backend.
- **Cloud sandbox file-sync seam** (`crates/exec/src/remote/mod.rs`): `SandboxRunner` gains
  optional `remote_home`, `upload_file`, `bulk_upload_files`, `delete_files` and
  `download_archive` methods (default explicit unsupported errors) with a `SandboxTransport`
  adapter for `FileSyncManager`; `SandboxBackend::with_profile_sync` resolves the remote home
  from the runner or backend default (`/root`, `/vercel/sandbox`), uploads the profile plan before
  runs and syncs back changed skills on cleanup while preserving upload-only credentials.
- **SSH options, agent and initial cwd** (`crates/exec/src/remote/{ssh,backend}.rs`,
  `crates/config/src/terminal.rs`): `terminal.ssh_agent` (`TERMINAL_SSH_AGENT`),
  `terminal.ssh_options` (`TERMINAL_SSH_OPTIONS`) and `terminal.credential_files`
  (`TERMINAL_CREDENTIAL_FILES`) parse and bridge through the profile terminal scope; SSH/SCP
  argument vectors add `-o IdentityAgent=<agent>` and extra `-o` options (ssh-agent/config
  inheritance stays the default). `ExecBackend::initial_cwd` lets SSH start new sessions in the
  configured remote cwd (`~` by default) instead of sending the host workspace path; observed
  remote cwds still take over for later turns.
- **Durable session cwd** (`crates/exec/src/session_cwd.rs`, `crates/tools/src/terminal.rs`):
  session cwd writeback is persisted atomically as owner-only `cwd-*.json` records under
  `<profile>/cache/terminal/session-cwd/` keyed by the session key (schema rejects mismatched
  keys, symlinks and corrupt records; 7-day pruning). `Terminal::use_session_scope` reloads from
  memory or disk, and remote/observed cwd origin is tracked so SSH resumes a remote `cd` after a
  tool-set rebuild or host-restart resume.
- **Requirement reporting/startup and periodic pruning** (`crates/exec/src/requirements.rs`,
  `crates/tools/src/terminal.rs`, `crates/cli/src/{main,tools_cmd}.rs`,
  `crates/exec/src/registry.rs`): Docker requirements now use the injectable
  `RequirementProbe::find_docker` + `probe_binary(..., "version")` (Podman naming/hints, missing
  binary/daemon reasons) while the host probe keeps install-location resolution. The CLI `chat`
  startup prints the upstream-style unavailable notice (`⚠ Terminal tool disabled: ... Run
  hermes doctor ...`) from a profile terminal requirement report, and `hermes tools terminal`
  prints SSH key/agent/options. `Registry::tick` now also prunes expired finished processes,
  completed-result receipts and old output logs (deterministic manual-clock seam).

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
  Daytona API key/SDK check, Docker binary/version probe via the injectable probe (host probe
  keeps install-location resolution), unknown backend error.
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
  stays read-only and records CLI-inline `poll_observed` dedup (gateway drains pass
  `skip_poll_observed=false` so a status check never suppresses a wake); `list` exposes
  `watch_patterns`/`watch_hit`, `notify_on_complete`, `persist_on_release`, `detached`, exit
  metadata; all existing actions (`list/poll/log/wait/kill/write/submit/close/resize/handoff`)
  and PTY/stdin semantics are preserved.
- **Wait/poll auto-promotion** (`crates/exec/src/registry.rs`): repeated `wait`/`poll` on a
  silent running process (`PROMOTE_AFTER_WAIT_POLL = 2`, bounded 512-entry observation table)
  flips `notify_on_complete` under the process state lock, appends the stop-polling note to
  `timeout_note`/`note`, and returns `notify_on_complete: true`. Honors
  `terminal.process_wait_auto_notify`, `display.background_process_notifications: off`, finite
  session delivery support, and caller ownership; an exit racing promotion returns the exit
  result instead of promising a notice nobody queued; changed output resets the streak.
- **Watcher routing, handoff and subagent process accounting**: `WatcherRoute` fields ride every
  watch/heartbeat/completion event and the checkpoint; process owner/session-key/handoff-note
  are mutable under `transfer_ownership`; `process_manage(action="handoff")` transfers a
  running child-owned process to the parent's owner/session key with a per-child cap (3),
  refusing exited, foreign or non-subagent callers. Delegated children spawn through a child
  registry view over the parent root (`child_view_for`), report `handed_off_processes`,
  `orphaned_processes` and `unread_completions` on their result before teardown, and their
  leftover processes are killed with lifecycle source `agent_close` (skipping
  `persist_on_release`).
- **CLI/RPC/gateway notification loops**:
  - Interactive CLI enables async process notifications, drains on each turn boundary and on a
    bounded idle tick while also advancing detached liveness/heartbeats, and runs a follow-up
    model turn for the notice text. One-shot finite sessions keep the upstream
    "async unsupported" envelope (completed work remains retrievable via receipts).
  - RPC (`ProfileBackend` + `RpcServer`) shares one process registry across turns, drains
    process and background-subagent notices into user-turn admission, and starts a post-turn
    notification turn when idle and no queued prompt remains.
  - Messaging gateway (`GatewayRouter`) polls idle routed sessions on a ticker, leaves busy
    sessions' notices queued, and admits drained notices as synthetic notification turns through
    the normal authorization/persistence path. API-server turns share a profile registry,
    enable async notifications, and prepend notices drained at turn admission to the model
    input; `PreparedGatewayTurn::input_text` threads that through buffered, streaming, runs,
    responses and session-chat routes. `display.background_process_notifications: off` drains
    without starting process wakes (subagent results still land).
- **Completed-result receipts and recovery edges**: processes finishing (exit or killed) write a
  bounded, credential-redacted `logs/process-results/proc_*.json` receipt atomically with mode
  0600; receipts prune by completion time after 7 days and to the newest 64. `Terminal` and
  `Registry::for_profile` restore receipts into read-only exited snapshots scoped to their
  owner/parent/session key (never replaying notices or adopting PIDs), so `process_manage`
  `poll`/`log`/`wait` can retrieve completed work when the owning conversation resumes.
  Checkpoints include session-key/parent/route/handoff metadata, recover them onto detached
  processes, and preserve live foreign-host checkpoint entries on read-merge-write while
  dropping dead/reused/sandbox entries.
- **Terminal session cwd/remote writeback basics** (`crates/tools/src/terminal.rs`): durable
  session cwd is shared keyed by profile+session across tool-set rebuilds and `/resume`
  (`use_session_scope`); observed cwds from container/SSH/sandbox shells are recorded and echoed
  when changed, fed into the next command's workdir, and preserved by `SandboxBackend::map_cwd`
  when already inside the sandbox root. Explicit transient `workdir` still neither moves nor
  echoes the session cwd; local tests and Docker/SSH/PTY semantics are unchanged.

### Extension: SSH sync, shell secrets, durable snapshots, output logs and verification ledger

- **SSH remote home, scp and tar sync** (`crates/exec/src/remote/ssh.rs`, `crates/exec/src/remote/ssh_sync.rs`):
  `SshBackend` detects/caches the remote home over SSH (`echo $HOME`, `/root` or `/home/<user>`
  fallback), creates the remote `~/.hermes` tree, uploads files with `scp` (batched parent
  `mkdir -p`), bulk-uploads through a tar archive piped to `tar xf - --no-overwrite-dir`, bulk-
  downloads `~/.hermes` with `*.sock` exclusions while tolerating only `: socket ignored`
  stderr lines on rc=2, and deletes with quoted `rm -f`. `FileSyncManager` is the bounded
  host->remote change tracker (content-confirmed mtime/size keys, transactional rollback on
  upload/delete failure) plus sync-back (download cap `terminal.sync_back_max_bytes` via default
  2 GiB, safe tar extraction rejecting traversal/absolute/link entries, mapped/inferred host
  paths, upload-only credential skip, retry with injected transport backoff and no retry on cap)
  and stale `hermes-sync-back-*` temp cleanup with owner-PID/age rules. `SshBackend` exposes
  these operations and `SyncTransport`; a manager can be attached for pre-command sync and
  teardown sync-back.
- **Shell secret in-memory handoff and durable snapshots** (`crates/exec/src/shell_secrets.rs`,
  `crates/exec/src/shell_state.rs`, `crates/exec/src/{local,docker,remote/ssh}.rs`,
  `crates/exec/Cargo.toml`): `CommandSpec.stdin_data` carries restore declarations to the shell
  over stdin (local/SSH/Docker/sandbox), never argv/env/disk. The snapshot dump filters profile
  `.env` names, names the session ever held, credential-shaped globs and URL-shaped values to a
  bounded NUL-delimited stdout marker parsed into the per-snapshot generation store; the
  snapshot's first line is `__hermes_sgen=<generation>`. Ordinary exports/functions/aliases stay
  in the private snapshot; secret values remain available next command (including readonly
  arrays and 80 KiB values). Local session snapshots are stored durably under
  `<profile>/cache/terminal/shell-state/hermes-snap-<hash>.sh` (private, 0600 temp + atomic
  rename, 7-day prune), reopened on a later host process for the same backend config and session
  scope, and kept on drop; non-durable/remote snapshots keep the previous temp cleanup.
- **Background process output-log lifecycle** (`crates/exec/src/registry_output.rs`,
  `crates/exec/src/registry.rs`, `crates/exec/src/local.rs`,
  `crates/tools/src/terminal/background.rs`): profile-bound local pipe background spawns write
  stdout+stderr to a 0600 append log at `logs/process-output/<id>.log`; the wrapped command
  records its exit status in `<id>.exit`. The registry tails the log, checkpoints `output_log`,
  adopts log-backed entries after restart (collecting the recorded exit, or `lost`/`backend_lost`
  when absent), skips PID liveness pruning for such adoptions, and never signals a recycled PID.
  Checkpoint merges keep foreign log handoffs whose log and exit/liveness still decide an
  outcome; exited logs are pruned after the 7-day result retention (or age when unexited). PTY
  and non-local background spawns keep the existing pipe behavior.
- **Persisted verification / `pipeline_status` ledger** (`crates/sqlite/src/verification_evidence.rs`,
  `crates/tools/src/terminal.rs`, `crates/cli/src/verify_cmd.rs`): bounded SQLite ledger at
  `<profile>/verification_evidence.db` (`meta`/`verification_events`/`verification_state`) gated
  by `HERMES_VERIFY_ON_STOP` or `agent.verify_on_stop`. Classifies foreground terminal commands
  against detected project verify commands (Node/Python/Make/script, interpreter/venv/wrapper
  normalization, `pipeline_status` attribution for leading piped verifiers, masking operators
  rejected, ad-hoc temp scripts when no canonical suite), records `verification_evidence`
  summary on the terminal result, records `hermes verify` runs (partial scopes as `targeted`),
  supports `mark_workspace_edited`, stale/shared-verify status, and bounded pruning (100 per
  session/root, 30-day age, 10k unreferenced cap, referenced state rows preserved).
- **Terminal default/config edges** (`crates/config/src/terminal.rs`, `crates/config/src/credentials.rs`,
  `crates/cli/src/tools_cmd.rs`): `terminal.degraded_mode: fail` now returns the fatal error
  envelope (`status: "error"`, `Failed to execute command: ...`) instead of the warn degraded
  envelope; `TerminalConfig` parses `font_family`, `daemon_term_grace_seconds`,
  `oneshot_completion_wait_seconds`, `sync_back_max_bytes` (and `TERMINAL_SYNC_BACK_MAX_BYTES`),
  with `sync_back_max_bytes` wired into SSH sync-back and summary output showing degraded mode,
  persistent-shell flags and sync cap. `ProfileEnv::names` exposes dotenv key names without
  values for the secret filter.

### Extension: vendor SDK input/session adapters, sudo askpass, dropped PATH restore and non-Unix fallback

- **Shared SDK helpers** (`crates/exec/src/remote/sdk.rs`): byte-exact stdin chunking
  (`stdin_chunks`, Modal 1 MiB chunks that may split a UTF-8 code point but preserve bytes),
  unique staged stdin paths, shell-quoted stdin-file redirect (`exec 0< file; rm -f file; cmd`),
  `bash [-l] -c` argv shaping, quoted `bash -c` command strings, env-export prefixes and tolerant
  result decoding. Unit tests cover chunk byte-exactness, quoting and argv shapes.
- **Modal SDK adapter** (`crates/exec/src/remote/modal.rs`): pure image resolution
  (`im-*` snapshot ids; registry images get pip `ensurepip` repair and Ubuntu/Debian
  `python3`/`python3-venv` setup commands), injectable `ModalSdk`/`ModalProcess` traits
  (`create_sandbox`, streaming `exec` with `write_stdin`/`finish_stdin`/`wait`,
  `snapshot_filesystem`, `terminate`) and `ModalSdkRunner` implementing `SandboxRunner`:
  prepare creates from registry/snapshot restore with app/timeout defaults, execute joins
  stdout/stderr with `\n`, streams stdin payloads in 1 MiB chunks, uploads files through
  base64-pipe stdin (`mkdir -p` + `base64 -d`), snapshots and terminates on stop. Deterministic
  fake SDK/process tests verify image specs, restore ids, chunking, uploads and teardown.
- **Daytona SDK adapter** (`crates/exec/src/remote/daytona.rs`): injectable `DaytonaSdk` trait
  and `DaytonaSdkRunner`: persistent resume by `hermes-<task>` name then legacy
  `hermes_task_id` label list/start, shaped resources (ceil GiB, 10 GiB disk cap), sandbox
  creation with labels/auto-stop=0, `$HOME` detection folded through
  `resolve_remote_home_cwd`, stdin staged via `upload_bytes` + mode `600` + shell redirect,
  quoted `bash [-l] -c` command dispatch, `remote_home` exposure, upload/delete helpers, and
  persistent stop vs non-persistent delete cleanup. Tests use a fake SDK recording lifecycle,
  exec, upload and permission calls.
- **Vercel SDK adapter** (`crates/exec/src/remote/vercel.rs`): injectable `VercelSdk` trait and
  `VercelSdkRunner`: disk rule validation (`0` or default 51200 only), create request shaping
  (pinned runtime drops image; snapshot restore drops runtime/image/timeout/disk source),
  deterministic transient retries through `retry_transient` (no sleeps), wait-for-running with
  terminal-state failure messages, `$HOME`/workspace-root/cwd resolution
  (`resolve_vercel_paths`), stdin staged through retrying `write_file` mode `0600` + redirect,
  `bash -lc/-c` command dispatch with env prefix, snapshot/stop/upload/delete helpers and
  `remote_home`. Fake SDK tests cover create/restore/runtime rules, terminal status, transient
  retry, staged stdin, snapshot and stop.
- **Sudo askpass/transform seam** (`crates/exec/src/sudo_askpass.rs`, re-exported from
  `hermes-exec`, wired into foreground `terminal` execution): quote-aware shell scanner and
  real-`sudo` word rewriter (stdin `-S -p ''` form and `SUDO_ASKPASS` prefix/suffix form),
  `env` option/assignment skipping, own-stdin/askpass option detection (`-S`/`-A` clusters,
  value-option skipping), distinct sudo command word collection for `-A -V` capability checks,
  background-sudo detection (compound `&`, groups/subshells, `case` conservatism), bash 3.2
  askpass prologue builder (FIFO helper, lock file, watchdog/fd 19 lifetime, fallback to stdin
  form), timeout-token filler (`timeout + 30`, fallback 120) and `CAPABILITY_PROBE`.
  `transform_sudo_command` emits askpass when supported and no sudo owns stdin, otherwise the
  stdin form with one password line per counted sudo; passwords never appear in the command.
  The terminal tool now applies this for foreground commands when `SUDO_PASSWORD` is configured
  and the persistent shell is not already consuming stdin for secret declaration restore;
  askpass setup failures fall back to the stdin form inside the prologue.
- **Login PATH restoration** (`crates/exec/src/shell_state.rs`,
  `crates/tools/src/terminal.rs`): ported `_append_dropped_path_entries` re-appends existing
  absolute parent PATH entries after a login profile resets PATH (Debian `/etc/profile`), in
  parent order without duplicates, skipping missing absolute dirs and no-op on Windows. The
  local persistent-shell bootstrap now prefixes this restore before sourcing init files and
  snapshotting, so the snapshot never pins a reset PATH over later spawns; unit tests execute
  the prelude against a reset `PATH`.
- **Non-Unix pipe fallback** (`crates/exec/src/local.rs`): the non-Unix local backend no longer
  fails outright; it runs commands through `cmd.exe /C` on Windows (`/bin/sh -c` on other
  non-Unix targets) with piped stdio, optional stdin handoff, spill-aware bounded capture,
  timeout kill, background spawn streams and an explicit `pty_fallback` marker when a PTY was
  requested (no pseudo-terminal allocation on those targets). The shell-shape helper is pure and
  unit-tested cross-platform; Unix PTY/query-responder behavior is unchanged.

### Extension: interactive sudo prompt seam, scoped cache, auth-failure invalidation and headless tips

- **Sudo password prompt/cache edges** (`crates/exec/src/sudo_prompt.rs`, exported from
  `hermes-exec`): `SudoPasswordCache` stores interactive passwords in memory keyed by scope
  (`session:<key>` or profile scope; never persisted), `SudoPrompt`/`SudoPromptOutcome` is the
  injectable interactive prompt seam (`Provided`/`Skipped`/`Timeout`/`Cancelled`/`Error`), and
  `resolve_sudo_password` applies upstream source precedence: configured `SUDO_PASSWORD` (never
  cached) > scoped cache > prompt (successful typed passwords are cached). `wrong_password_failure`
  ports the anchored sudo/sudo-rs rejection regex (counted attempts, `Sorry, try again`,
  `Authentication failed, try again`, prompt-prefixed lines) and
  `invalidate_cached_sudo_on_auth_failure` drops only a cached (never env-configured) password
  after a real sudo invocation is rejected. `append_sudo_headless_tip` adds the gateway /
  no-user `SUDO_PASSWORD` guidance for headless failure substrings, and
  `register_sudo_password_for_redaction` registers typed/configured passwords as exact
  profile-scoped secret-source values before they reach stdin.
- **Terminal wiring** (`crates/tools/src/terminal.rs`): `Terminal::with_sudo_prompt` injects the
  interactive prompt (host CLI/TUI glue or tests) and the terminal keeps a scoped
  `SudoPasswordCache`. Foreground execution now resolves configured/cached/prompted passwords,
  registers them for redaction, keeps the password only on stdin (`-S`/askpass forms unchanged),
  marks `sudo_cache_cleared: true` on the result when a rejected cached password is dropped, and
  appends the gateway headless sudo tip when applicable. Configured `SUDO_PASSWORD` precedence
  and background-spawn/secret-restore skip behavior are preserved.
- **Tests**: `crates/exec/src/sudo_prompt.rs` (cache/precedence/prompt outcomes, rejection regex
  shapes/line anchoring, invalidation gates, headless tips, redaction registration) and
  `crates/tools/tests/terminal.rs` (scripted runner: prompt once + cache reuse + rejection clears
  cache + next prompt skip; configured `.env` password wins with no prompt; password never in
  command text and only on stdin).

### Extension: verification-on-stop closed loop and process-config consumption

- **Automatic workspace-edit staleness** (`crates/tools/src/dispatcher.rs`): successful
  `write_file` and `patch` results record their resolved/created/modified paths into the
  dispatcher's per-turn mutation set (`begin_turn` clears it) and call
  `mark_workspace_edited` (when the ledger is enabled) using the first recognized project
  parent, else the workspace root, else the first parent. Failed/blocked/errored results and
  prose-only edits do not mark stale. One-shot CLI sessions now scope the process registry with
  the session id before their turn so terminal evidence and file-tool staleness share the
  session key.
- **Verify-on-stop guard** (`crates/sqlite/src/{verification_evidence,verification_stop}.rs`,
  `crates/runtime/src/lib.rs`, `crates/tools/src/dispatcher.rs`, forwarded through the CLI, RPC
  and gateway dispatcher wrappers): `verify_on_stop_enabled` now handles env precedence, bool,
  truthy/falsy and surface-aware `"auto"` (messaging platforms/sources disable it, matching
  upstream's non-messaging surface set). `build_verify_on_stop_nudge` ports prose/prose-filename
  suppression, all-edited-workspace snapshots, status detail with bounded evidence summary,
  changed-path formatting (8 + remainder), canonical verifier command guidance (first 3),
  manifest/static recipe start detection (`hermes verify --json` hint), canonical-temp ad-hoc
  script guidance, bounded attempts (2), and the unattributed-run warning. `last_unattributed_run`
  tracks verify commands whose exit status the shell could not attribute (masking operators or a
  pipeline without `PIPESTATUS`), clears on scored evidence/verify runs, and suppresses the
  warning once newer evidence exists. The native turn loop exposes
  `ToolDispatcher::verification_stop_nudge`; when a text answer has a nudge and calls remain,
  the candidate answer + synthetic user nudge become transient next-request rows and the loop
  continues (bounded attempts + remaining model-call budget; on the last allowed call the
  candidate commits instead of hitting a budget error). Resolved `verification_evidence` paths
  canonicalize the nearest existing ancestor so symlinked temp roots keep matching state rows.
- **Config consumption** (`crates/config/src/terminal.rs`, `crates/exec/src/registry.rs`,
  `crates/tools/src/terminal/background.rs`, `crates/cli/src/main.rs`):
  `terminal.daemon_term_grace_seconds` (negative floored to 0) feeds the profile process
  registry's SIGTERM→SIGKILL grace; 0 disables escalation (SIGTERM only).
  `terminal.oneshot_completion_wait_seconds` feeds `Registry::wait_for_pending_completions`
  (bounded linger over only `notify_on_complete` processes, optional task-owner filter, shared
  deadline, `waited`/`completed`/`timed_out`, `<= 0` disables, deterministic completion/timeout
  tests) and the one-shot CLI calls the linger before registry teardown. One-shot sessions keep
  the existing async-unsupported notification envelope, so processes without a completion
  contract are not waited on.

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
  SSH argument shaping/cwd coercion/fake-CLI execution/missing binary; observed remote cwd under
  the sandbox root preserved by `map_cwd`.
- `crates/exec/src/capture.rs`: lazy spill/backfill/cap/prune.
- `crates/exec/src/shell_state.rs`: quoting, marker parsing, bootstrap/wrapper/cwd/exports,
  `persist_env=false`, per-session variable exclusion.
- `crates/exec/src/registry.rs` (`depth_tests`): fake backend + manual clock + fake probe for
  watch redaction/rate limiting/lifetime, global breaker trip/release, heartbeat deltas/quiet
  ticks/exit, persist-on-release lifecycle vs explicit kill, checkpoint redaction/recovery/
  dead+reused+sandbox skip/gone pruning, detached kill, acknowledged poll, wait/poll
  auto-promotion + opt-out/deliverability/ownership + output-reset + exit-race, handoff routing
  and handoff-note rendering, redacted/scoped/restored/pruned receipts, foreign live checkpoint
  merge and routing/handoff checkpoint recovery.
- `crates/tools/src/terminal/hints.rs`: hint precedence/patterns/scan window/wrapper cd/masked
  success shapes.
- Extension tests (same modules): SSH control-dir squatter/XDG/length resolution, fake-CLI
  `-O exit` cleanup of plain+sibling sockets, fake-CLI timeout probe; sandbox prepare
  restore-failure fallback/single prepare/legacy migration/Vercel matching delete/non-persistent
  skip/Daytona lifecycle; Vercel transient classification + deterministic retry helper; Daytona
  resource/label/home helpers; requirement report selection/auth details + missing ssh/scp;
  shell init expansion/order/bootstrap capture and temp-dir fallback; pipeline-status surfacing;
  sandbox spill redaction; spill symlink refusal + 0600 mode on Unix; doctor/tools-terminal
  detail assertions.
- `crates/tools/tests/terminal.rs`: persistent shell cwd/exports/cwd echo/workdir isolation,
  `local_persistent=false`, foreground spill metadata/redaction/small-output omission, refusal
  scope, injected cloud runner + request routing, unconfigured SSH degraded requirement result,
  async-enabled background notify/heartbeat/watch envelope, remote observed cwd writeback across
  rebuilt tool sets, and receipt retrieval by a fresh Terminal.
- `crates/tools/src/terminal/process.rs`: `process_manage` poll auto-promotion/handoff CLI/TUI
  seam plus existing stdin/PTY/resize behavior. `crates/tools/src/delegation.rs` tests child
  process accounting (`handed_off`/`orphaned`/`unread`) and teardown.
- `crates/rpc/tests/subagents.rs`, `crates/gateway/src/router/tests.rs`: deterministic fake
  runners proving RPC admission/post-turn notice drains and gateway idle/busy notification
  admission. `crates/cli/tests/terminal.rs`: interactive CLI completion-notice follow-up turn
  plus the preserved one-shot/PTY/background tests. `crates/cli/tests/{terminal,doctor_cli}.rs`,
  `crates/cli/src/tools_cmd.rs`: existing terminal/process behavior preserved; doctor diagnostic
  and `tools terminal` summary covered.
- **Extension validation (file sync, cwd durability, requirements/startup, pruning)**:
  `crates/exec/src/remote/profile_sync.rs` (skills/cache/credentials enumeration, legacy cache,
  generated cutoff, master-store refusal + service-token carve-out, symlink/escape refusal),
  `crates/exec/src/remote/mod.rs` (runner-home cloud upload + sync-back skill apply/credential
  retention), `crates/exec/src/remote/ssh.rs` (agent/extra option shaping, config initial cwd,
  fake-CLI profile tar upload), `crates/exec/src/session_cwd.rs` (round-trip, scoping, 0600/0700
  modes, corrupt/symlink/mismatched rejection, pruning), `crates/exec/src/requirements.rs`
  (injectable Docker missing/stopped/Podman-ready matrix, SSH agent/options detail lines),
  `crates/exec/src/registry.rs` (manual-clock `tick` pruning of finished processes, receipts and
  output logs), `crates/config/src/{terminal,terminal_scope}.rs` (SSH agent/options and
  credential list YAML/env/scope), `crates/tools/tests/terminal.rs` (durable cwd record on disk
  and reload, startup notice reason, cloud runner profile-sync wiring),
  `crates/cli/tests/terminal.rs` (chat startup notice on stderr). These extend the existing
  local/PTY/SSH/cloud fake-runner determinism without network or wall-clock sleeps.

- Extension validation: `crates/exec/src/shell_secrets.rs` (record parsing/closing marker,
  generation-bound restore, large marker split preserving unterminated output),
  `crates/exec/src/shell_state.rs` (secret exports absent from snapshot while readonly/arrays/
  large values survive stdin handoff, durable snapshot reopen), `crates/exec/src/remote/ssh_sync.rs`
  (fake transport upload/delete/rollback, sync-back apply/infer/upload-only skip/retry/backoff/
  cap, tar safe extraction, stale temp cleanup), `crates/exec/src/remote/ssh.rs` (fake CLI
  remote-home, scp, tar upload/download with socket-ignored tolerance, delete, fallback),
  `crates/exec/src/registry_output.rs` (adoptable path, exit marker shell trap, pruning, log
  delta truncation), `crates/exec/src/registry.rs` (file-backed local spawn capture/exit marker,
  foreign log handoff preservation, recycled-PID log adoption with recorded exit),
  `crates/sqlite/src/verification_evidence.rs` (pipeline classification/masking/wrappers/node
  scripts, persisted staleness, disabled inert ledger, workspace verify clearing, per-session
  cap), `crates/tools/tests/terminal.rs` (terminal secret snapshot leak check, durable shell
  export across Terminal rebuild, `degraded_mode=fail` error envelope, terminal
  `verification_evidence` + persisted status), `crates/cli/tests/verify_cli.rs` (`hermes verify`
  ledger record), `crates/cli/src/tools_cmd.rs` (terminal summary config lines).
- Extension validation (verify-on-stop closed loop + config consumption):
  `crates/sqlite/src/verification_stop.rs` (auto/bool/token/surface enablement, prose filtering,
  nudge commands/recipe/paths/bounds, multi-workspace snapshots, shared verify clearing,
  unattributed-run warning and clear, canonical temp hint, recipe detection);
  `crates/runtime/tests/verification_stop.rs` (continuation with transient candidate+nudge rows,
  attempt bounds, last-call candidate commit without budget error, durable history excludes
  scaffolding); `crates/tools/tests/verification_stop.rs` (successful write_file/patch auto stale
  marking, prose-only skip, scored pipeline clearing, profile config kill-grace/one-shot getters
  and negative floor); `crates/exec/src/registry.rs` (`kill_grace_zero` SIGTERM-only escalation
  disable and clamps, `oneshot_linger` completion wait/timeout/owner filter/zero disable/no-op).

## Parity notes and documented gaps

- **Cloud SDK adapters**: Modal/Daytona/Vercel ship both injectable `SandboxRunner` seams and
  low-level vendor SDK client traits (`ModalSdk`/`DaytonaSdk`/`VercelSdk`) with adapters
  covering image/restore shaping, stdin streaming/staging, session resume, `$HOME`/cwd
  resolution, transient retries, snapshots and teardown. No live vendor HTTP/SDK client is
  bundled or exercised against a real remote sandbox; production hosts still inject a transport
  implementing those traits. Modal client caching/flights, Daytona session token refresh and
  remote sudo askpass across sandbox restarts are not ported.
- **SSH fidelity**: the CLI shape, ControlMaster socket naming/cleanup, cwd coercion, remote-home
  detection, scp upload, tar bulk upload/download sync-back and delete are ported with injectable
  fake-CLI tests; `ssh_agent`/`ssh_options` add agent and extra `-o` options while defaulting to
  ssh-agent/ssh_config. The terminal tool now auto-enumerates profile skills, configured
  `terminal.credential_files` and cache dirs into `FileSyncManager` and starts in the configured
  remote cwd; external skill dirs, multi-user/profile snapshot sync beyond the remote `.hermes`
  tree and Windows multiplex behavior are not exercised. Unconfigured host-side credential file
  changes after startup rely on the cached upload-only set until backend rebuild.
- **Terminal policy/managed scope**: `terminal_scope` covers defaults, profile `.env`, launch
  overlay and profile config; administrator-managed terminal overlay, deferred policies and
  gateway per-turn scope installation are not wired (Terminal reads the profile directly unless
  a scope is explicitly bound). `degraded_mode=fail` now returns the fatal error envelope;
  `auto_source_bashrc`/`shell_init_files` are consumed by the local bootstrap and login PATH
  entries dropped by user profiles are restored before the snapshot. Interactive sudo
  prompting/caching now has an injectable `SudoPrompt` seam with scoped in-memory cache,
  wrong-password invalidation and headless tips, but no default `/dev/tty` hidden reader or CLI
  approval human-input hook is wired yet (hosts must inject a prompt), and the sudoers
  `sudo -n true` NOPASSWD probe before prompting is still not ported. Askpass rewriting is skipped
  when the persistent shell's secret-declaration restore already owns stdin or for background
  spawns.
- **Shell state**: bash-specific snapshot wrapper; secret exports now travel through the
  in-memory generation handoff over command stdin and local snapshots are disk-durable per
  profile/backend/session key. Session cwd writeback is now also disk-durable per profile/session
  under `cache/terminal/session-cwd/`, including observed remote cwds. Remaining: per-task
  delegation shell-state chains, secret handoff across process restarts (by design secrets are
  lost after restart while ordinary exports persist), and host-side cwd sanitization for every
  explicit remote workdir edge. Pipeline status is surfaced in the result and consumed by the
  verification ledger. Local backend remains Unix-only.
- **Spill / background output logs**: foreground spill is wired through local/Docker/SSH/sandbox
  `run`; profile-bound local background pipe spawns externalize output to
  `logs/process-output/<id>.log` with exit markers, checkpoint `output_log` adoption, foreign
  handoff preservation and retention pruning. Remaining: worker-process detection for remote/
  sandbox background spawns (those still use live pipes/log-delta polling only where already
  implemented); periodic hosts calling `Registry::tick` prune expired finished entries, receipts
  and output logs deterministically (pruning also runs on spawn/completion). Completed-
  result receipts (`logs/process-results`, 7-day/64-cap) and checkpoint recovery edges are ported,
  with receipt ownership limited to exact owner/parent/session-key matches (no SQLite compression
  lineage resolution) and receipt redaction using the registry's redactor. Spill redaction runs
  at finalize (raw spill exists briefly with 0600 permissions), matching upstream's post-write
  redaction pass.
- **Process registry/notifications**: completion/watch/heartbeat notices are wired into
  interactive CLI, RPC, messaging-router and API-server turn admission/drain paths and rendered/
  redacted through the shared lifecycle; wait/poll auto-promotion, acknowledge/poll-observed
  semantics, watcher routing fields, subagent handoff/accounting and persisted completed-result
  receipts are ported. Still not ported: a background heartbeat/watcher thread (hosts drive
  `tick`/`heartbeat_tick`/`poll_notifications` deterministically; gateway/router loops tick on
  their own intervals), persistent watcher descriptors/`pending_watchers` for platform pushes,
  systemd scopes/owner-death supervision, foreign checkpoint worker output-log adoption across
  profiles, hosted-scope visibility filters, and compression-lineage ownership checks. One-shot
  finite CLI sessions deliberately keep the async-unsupported envelope and do not linger/wake on
  background completions (upstream's one-shot linger is not ported), although their completed
  receipts remain retrievable. Gateway API-server turns drain notices at admission/post-turn via
  the shared runner rather than self-posting an idle HTTP wake.
- **Cross-platform**: POSIX shell/SSH/fake-CLI tests are gated `cfg(unix)`; local PTY/shell
  execution remains Unix-only as before. Registry fakes, requirement probes, config scope,
  snapshots and hint logic are platform-neutral.
- **Extension gaps**: real Cloud SDK/CLI adapters remain injectable seams only (the `prepare`
  lifecycle/retry/classification helpers are host-side contracts, not bundled vendor clients).
  SSH sync-back/scp execution and remote-home detection are implemented as backend/manager seams
  but not auto-wired to profile credential traversal. File-tool writes now call
  `mark_workspace_edited` automatically and the verify-on-stop nudge/continuation guard runs in
  the native turn loop (transient synthetic rows; bounded attempts), with surface-aware `"auto"`
  and unattributed-run warning. `daemon_term_grace_seconds` and
  `oneshot_completion_wait_seconds` now feed the process registry's kill-grace and
  one-shot-linger seams; one-shot sessions still keep the async-unsupported notification
  envelope, so only completion-contract processes are lingered, and `font_family` remains a
  parsed UI default only. Pipeline/verification classification is a bounded parser (not every
  shell construct upstream accepts).

## Added / moved / deleted files

Added:
- `crates/config/src/terminal_scope.rs`
- `crates/exec/src/registry_output.rs`
- `crates/exec/src/remote/ssh_sync.rs`
- `crates/exec/src/remote/profile_sync.rs`
- `crates/exec/src/session_cwd.rs`
- `crates/exec/src/shell_secrets.rs`
- `crates/sqlite/src/verification_evidence.rs`
- `crates/exec/src/remote/mod.rs`, `remote/ssh.rs`, `remote/modal.rs`, `remote/daytona.rs`,
  `remote/vercel.rs`, `remote/snapshots.rs`
- `crates/exec/src/requirements.rs`
- `crates/exec/src/shell_state.rs`
- `crates/tools/src/terminal/hints.rs`
- `crates/tools/tests/terminal.rs`
- `docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`

Modified (central edits kept narrow): `crates/config/src/{lib,terminal}.rs`,
`crates/exec/src/{lib,backend,capture,docker,local,registry,remote/mod}.rs`,
`crates/runtime/src/subagent.rs`,
`crates/tools/src/terminal.rs`, `crates/tools/src/terminal/{background,process}.rs`,
`crates/tools/src/{delegation,dispatcher,registry}.rs` (boxed `Tool::Terminal` variant),
`crates/cli/src/{doctor_cmd,interactive,main,tools_cmd}.rs`, `crates/cli/Cargo.toml`,
`Cargo.lock`, `crates/cli/tests/{doctor_cli,terminal}.rs`,
`crates/rpc/src/{backend,server}.rs`, `crates/rpc/tests/subagents.rs`,
`crates/gateway/src/{router,routes}.rs`, `crates/gateway/src/router/tests.rs`,
`crates/gateway/src/api_server/{mod,runs,sessions,responses}.rs`,
`crates/gateway/src/api_server/dashboard/mod.rs`,
`crates/tools/tests/terminal.rs`, `docs/parity/AGENT_OBSERVABILITY_PARITY.md`,
`docs/parity/TERMINAL_PROCESS_BACKENDS_PARITY.md`.

Moved/deleted: none.

Follow-up pass added `crates/exec/src/registry_output.rs`,
`crates/exec/src/remote/ssh_sync.rs`, `crates/exec/src/shell_secrets.rs`,
`crates/sqlite/src/verification_evidence.rs`; moved/deleted none. Modified
`Cargo.lock`, `crates/config/src/{credentials,terminal}.rs`,
`crates/exec/Cargo.toml`, `crates/exec/src/{backend,docker,lib,local,registry,shell_state}.rs`,
`crates/exec/src/remote/{mod,ssh}.rs`, `crates/sqlite/src/lib.rs`,
`crates/tools/src/terminal.rs`, `crates/tools/src/terminal/background.rs`,
`crates/tools/tests/terminal.rs`, `crates/cli/src/{tools_cmd,verify_cmd}.rs`,
`crates/cli/tests/verify_cli.rs`, and this document. No `PORT_SPEC` files were edited.

Latest follow-up pass added `crates/exec/src/remote/profile_sync.rs` and
`crates/exec/src/session_cwd.rs`; moved/deleted none. Modified
`crates/config/src/{terminal,terminal_scope}.rs`,
`crates/exec/src/{backend,lib,registry,remote/mod,remote/ssh,requirements}.rs`,
`crates/tools/src/terminal.rs`, `crates/tools/tests/terminal.rs`,
`crates/cli/src/{main,tools_cmd}.rs`, `crates/cli/tests/terminal.rs`, and this document. No
`PORT_SPEC` files were edited.

Latest vendor-adapter/sudo/fallback pass added:
- `crates/exec/src/remote/sdk.rs`
- `crates/exec/src/sudo_askpass.rs`

Moved/deleted: none. Modified `crates/exec/src/lib.rs`, `crates/exec/src/local.rs`,
`crates/exec/src/shell_state.rs`, `crates/exec/src/remote/mod.rs`,
`crates/exec/src/remote/{modal,daytona,vercel}.rs`, `crates/tools/src/terminal.rs`, and this
document. No `PORT_SPEC` files were edited.

- Latest verification/process-config pass added:
- `crates/sqlite/src/verification_stop.rs`
- `crates/tools/tests/verification_stop.rs`
- `crates/runtime/tests/verification_stop.rs`

Moved/deleted: none. Modified `crates/sqlite/src/{lib,verification_evidence}.rs`,
`crates/runtime/src/lib.rs`, `crates/tools/src/{dispatcher,terminal/background}.rs`,
`crates/exec/src/registry.rs`, `crates/config/src/terminal.rs`,
`crates/cli/src/{main,interactive,verify_cmd}.rs`, `crates/rpc/src/backend.rs`,
`crates/gateway/src/api_server/mod.rs`, and this document. No `PORT_SPEC` files were edited.

Latest interactive-sudo pass added:
- `crates/exec/src/sudo_prompt.rs`

Moved/deleted: none. Modified `crates/exec/src/lib.rs`, `crates/tools/src/terminal.rs`,
`crates/tools/tests/terminal.rs`, and this document. No `PORT_SPEC` files were edited.
