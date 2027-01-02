# `execute_code` sandbox depth, lifecycle and output parity

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`tools/code_execution_tool.py`, `tools/code_execution_lifecycle.py`,
`tools/code_execution_env.py`, `tools/code_execution_rpc.py`, `tools/code_kernel.py`,
`tools/code_kernel_remote.py`, `cron/lifecycle_guard.py`, `approval/gate.py`,
`gateway/restart.py`, `hermes_cli/profiles.py`, `terminal_backends/local_pythonpath.py`, and the
execute-code tests under `tests/tools/` (session kernel, remote kernel, file RPC, lifecycle
guard/inert text, Windows env, output redaction, modes, spill, owned process group, child-env
supervisor identity, launchd/service detection).

This slice is a bounded, coherent extension of the existing local persistent session kernel.
Existing persistent local Python state, schema/approval gates, loopback tool RPC, project and
strict modes, and CLI/gateway wiring are preserved. No `unsafe` is used, no vendor SDK is
bundled, and no `PORT_SPEC` file was edited.

## Implemented

### Remote sandbox and file-RPC seams

- `crates/exec/src/code/remote.rs`: `RemoteCodeBackend` implements `CodeExecutionBackend` over
  the injectable `SandboxRunner` seam (`RemoteRequest` now carries optional `stdin_data` so
  base64 file ships never enter command arguments). It verifies Python 3 remotely, prefers a
  detached per-owner remote session kernel (file cell protocol `cell_req_*.json` /
  `cell_res_*.json`, liveness probe, reset/death respawn, idle reap on acquire, LRU cap,
  owner disposal, fail-open to per-call), and otherwise stages `hermes_tools.py` (file
  transport) + `script.py` in a private temp directory, serves file RPC while the script runs,
  cleans up the sandbox directory on every path, and maps exit 124/130/non-zero to
  timeout/interrupted/error. The remote kernel runner is generated from the shared cell source.
- File-RPC poller (`poll_file_rpc_once` / `poll_file_rpc_loop`) shares the local RPC pipeline
  (`handle_rpc_line`): constant-time token check, allow-list intersection, call budget,
  blocked terminal background parameters, tool error log and result error extraction.
  Malformed/unauthorized/malformed-seq requests are removed without a response; valid
  responses are shipped owner-only atomically (`base64 -d` over stdin + `umask 077`).
- `crates/exec/src/code/runner.rs`: `generate_hermes_tools_module_with_transport`
  (`RpcTransport::Uds` | `RpcTransport::File`) ports upstream's file transport stub (sequence
  lock, atomic `req_` write with mode 0600, adaptive response poll, cleanup). `kernel_runner_source`
  and `remote_kernel_runner_source` generate the local and remote runners from one
  `RUNNER_CELL_SOURCE`.
- Remote process-tree kill uses `pkill -P` / `kill` / `rm -rf`; synchronous owner disposal
  also signals through `SandboxRunner::signal` and schedules shell cleanup.

### Lifecycle/AST guard and blocked operations

- `crates/exec/src/code/lifecycle.rs`: pure-Rust conservative Python lexer/straight-line
  classifier mirroring upstream `code_execution_lifecycle.py`: inert imports allowlist, safe
  builtins, bound-name tracking, disallowed def/lambda/class/comprehension/branch/loop/try
  and introspection/process attributes, with bounded token/depth limits so parser exhaustion
  fails closed. F-strings are now classified like upstream `JoinedStr`/`FormattedValue`: literal
  text and doubled braces are inert, each `{expr}` is lexed and checked against the same
  bound-name/sink rules (conversion/debug/simple format specs accepted; nested format-spec
  expressions and malformed f-strings fail closed). Gateway lifecycle patterns cover
  `hermes gateway restart/stop/uninstall`, `launchctl` gateway labels, `systemctl` gateway units,
  gateway kills, profile-flag self-targeting, and host-interpreter kill detection
  (pkill/killall/taskkill/Stop-Process, pgrep/pidof feeds, Python argv lists, option values
  ignored). Rejection text matches upstream, including the owned-process (`proc_…` / explicit
  PID) message.
- `contains_launchctl_submit_command` ports upstream's execution-aware neutral-label
  `launchctl submit`/`bootstrap` detection (shell tokenization with quote splicing, transparent
  wrapper peeling for sudo/doas/env/nice/timeout/pkexec/systemd-run/... and env assignments,
  plus bounded command-string rescanning for `sh -c`, `su -c`, `env -S`). It is checked by the
  cell lifecycle rejection path (including quoted shell snippets in non-inert Python cells)
  while inert documentation cells remain allowed.
- Bounded referenced-script recursion ports upstream `scan_gateway_lifecycle`: shell `-c`
  payloads and scripts referenced by `bash`/`sh`/`.`/`source`/wrapper chains are followed with
  configurable limits (`LifecycleScanLimits`: depth 8, 1 MiB text budget, 1 MiB per script,
  1,024 paths, 16,384 lines, 64 KiB line cap), cycle/visited dedupe, relative resolution against
  the referencing script's directory, and an injectable `ScriptRead` reader seam
  (`Text`/`Missing`/`Unscannable`). Budget exhaustion and unscannable executed references fail
  closed with named refusals; missing/benign/cyclic graphs stay allowed.
- `crates/exec/src/code/supervision.rs`: gateway supervision identity seams port
  `gateway/restart.py` and `hermes_cli/profiles.py`: `launchd_job_label` /
  `launchd_service_label` (`ai.hermes.*` from `XPC_SERVICE_NAME` or forwarded
  `HERMES_LAUNCHD_LABEL`, darwin-only service gate), `is_gateway_supervisor_process` (systemd
  `INVOCATION_ID`, launchd labels, s6, external-supervisor truthy), `is_supervised_gateway_launch`
  (adds `HERMES_SUPERVISED_CHILD`), `detect_gateway_supervisor`, injectable
  `gateway_supervised_with` over environment + PID-file ownership (`_HERMES_GATEWAY=1` requires a
  supervised-launch marker; the legacy unmarked port gateway keeps PID-file ownership), and
  `current_profile_name_with` (bound home override, `HERMES_PROFILE_NAME`/`HERMES_PROFILE` pin,
  default/profiles/custom layout).
- `crates/tools/src/execute_code.rs`: when gateway supervision resolves for the active profile's
  live `gateway.pid`, valid cells are checked before the backend runs; inert documentation cells
  pass through. The tool accepts an injectable environment map (`with_environment`) for
  deterministic supervision/profile checks. The existing whole-script approval gate is unchanged.
- Blocked terminal background parameters (`background`, `pty`, `notify`, `notify_on_complete`,
  `watch_patterns`, `heartbeat`, `persist_on_release`) are enforced in both local and file-RPC
  paths and covered directly by tests.

### PYTHONPATH and interpreter environment preparation

- `crates/exec/src/code/env.rs` ports upstream `_build_child_env` `PYTHONPATH` preparation as
  `PythonPathSettings` / `PythonPathConfig` / `PreparedPythonPath` with injectable path
  resolution and `sys.prefix` probe seams (`prepare_child_pythonpath_with`; OS-backed
  `prepare_child_pythonpath`). Hermes-owned entries are stripped by exact path provenance
  (repo-root resolved/lexical/profile-rehome/junction aliases plus supplied site-packages,
  preserving descendants, empty components and entry order), a validated runtime venv
  site-packages path can be restored, the Hermes repo root is prepended only when the child
  interpreter is the Hermes environment (`same path`, resolved realpath, or probed `sys.prefix`
  equality), and project `VIRTUAL_ENV`/`CONDA_PREFIX` interpreters omit the root. Path
  comparison and separators honor Windows case/semicolon semantics.
- Interpreter version and prefix probe caches are bounded FIFO (32 entries, success-only;
  transient spawn/timeout failures retry next call) matching upstream `_PROBE_CACHE_MAX`.
  `LocalPythonBackend` accepts `PythonPathSettings` (`with_python_path_settings`); the default
  resolves `HERMES_PROJECT_ROOT`/`HERMES_INSTALL_ROOT` (falling back to the checkout root).

### Stale-imported-module warnings

- Runner source records module file mtime/spec and reports changed project modules once;
  host validates dotted identifiers, caps and redacts the warning, merges it with output
  truncation warnings, and exposes `stale_modules` on `CellOutcome`. Reloading updates the
  spec/mtime and stops the warning (upstream behavior, covered with a deterministic mtime
  bump and reload test).

### Interrupted-cell cancellation

- `CodeRequest` carries an optional `CancellationToken` and optional interrupt reason;
  `Tools::invoke_internal` passes the live turn token to `ExecuteCode::invoke_with_cancel`.
  Local cell driving selects on cancellation during kernel/RPC waits, kills and discards the
  kernel, and returns `CellStatus::Interrupted` with state-loss error; pre-cancelled requests
  return interrupted without spawning Python. Remote kernel polling and per-call launch also
  observe cancellation. Tool formatting appends `[execution interrupted — reason]` (or
  `[execution interrupted]`).

### Windows process tree and watchdog-safe runner

- `crates/exec/src/code/process.rs`: injectable `ProcessTree` trait (`SystemProcessTree` uses
  POSIX process-group signals or Windows `taskkill /PID <pid> /T [/F]`); `Kernel`,
  `CellAbort` and Drop route teardown through the trait, with deterministic fake-tree tests.
  Windows kernel spawn uses `CREATE_NO_WINDOW`; the generated runner has a fail-open parent
  watchdog that pops `HERMES_KERNEL_PARENT_PID` before user code, opens a non-inheritable
  `SYNCHRONIZE` handle via ctypes on Windows only, and exits on parent death.
- `LocalPythonBackend::with_process_tree` allows injecting a recording/fake tree.

### Bounded output/spill and environment parity

- Runner-side `>1 MB` stdout spill (`cell_NNNNNN_stdout.txt`) uses exclusive create with
  `O_NOFOLLOW` and 0600; the host reads only a bounded regular direct child of the staging
  directory (canonical parent check, symlink/FIFO/oversize refusal), removes the raw copy,
  and republishes the full sanitized text under `<profile>/cache/exec` (0600 file; existing
  cache directory loses world bits only, keeping group bits). The sanitized spill overrides
  the clipped head spill/warning with upstream text.
- Tool output redacts ANSI/secret-shaped text before capping; kernel-death errors, timeout
  messages, interrupt reasons and kernel notes are sanitized too. Spill metadata and warnings
  preserved.
- Environment scrub now matches upstream precedence: explicit passthrough opt-in overrides
  the secret-substring block while provider/messaging/internal credentials remain refused;
  toolchain names supported; operational `HERMES_*` exact allowlist, Windows essential names,
  TZ, `HERMES_DELEGATED_CHILD_CONTEXT` fence and Kanban identity/DB/board scrub rules ported.
  The tool resolves `terminal.env_passthrough` from the profile config and `ProfileEnv`
  (profile `.env`/layers) and feeds it through the request; integration test covers the child.
- Project-mode interpreter selection now mirrors upstream `_resolve_child_python`: executable
  `VIRTUAL_ENV`/`CONDA_PREFIX` candidates must pass a Python 3.8+ probe (bounded 5s wait,
  process-verdict cache, transient spawn/timeout failures retried); a broken/old venv falls back
  to the PATH interpreter instead of trying an unrelated `CONDA_PREFIX`. Strict mode ignores the
  project interpreter; the configured override error is unchanged. The probe/clock/env/path lookup
  are injectable (`resolve_python_with`, `probe_cached_with`) for deterministic tests.
- Project/strict cwd behavior preserved and newly asserted (project workspace vs strict
  staging dir, secret scrubbing).

## Deterministic tests

All new tests avoid wall-clock sleeps for correctness; fake runtimes, scripted handlers,
fake process trees, mtime pinning and Python-availability guards are used. POSIX shell/Python
helpers are gated or skipped when unavailable.

- `crates/exec/src/code/lifecycle.rs`: upstream inert documentation cells, process-reaching
  cells (imports, earlier-cell helpers, dunder walk, parser exhaustion, scoped/conditional
  bindings, assert/walrus), f-string inert expressions and fail-closed f-string cases,
  rejection span text, host-interpreter kills vs unrelated commands, profile-flag
  self-targeting, line-continuation/quote splicing, neutral-label `launchctl submit`/`bootstrap`
  wrappers and quoted-data non-matches, bounded referenced-script recursion (nested `sh -c`,
  relative path resolution, cycles, missing scripts, budgets and unscannable refusals).
- `crates/exec/src/code/supervision.rs`: launchd label/service detection (direct/grandchild/
  app-coalition/darwin gate), systemd/s6/external/supervised-child marker matrix, supervised
  gateway PID ownership with inherited `_HERMES_GATEWAY` refusal, profile-name precedence and
  layout validation.
- `crates/exec/src/code/env.rs`: credential scrub, Windows essentials, delegated-child
  Kanban fence/location, passthrough precedence/provider refusal, toolchain allowlist,
  project interpreter Python 3.8+ probe/executable/fallback matrix, broken-venv vs CONDA_PREFIX,
  transient probe failure retry/cache and override error, Hermes-owned PYTHONPATH stripping,
  profile-rehome/junction aliases, Windows case/separator semantics, external vs Hermes
  interpreter root inclusion, runtime path restoration, bounded FIFO probe caches.
- `crates/exec/src/code/process.rs`: `taskkill` argument shapes, watchdog env Windows-only /
  invalid PID fail-open, guarded watchdog source, fake process tree recording.
- `crates/exec/src/code/runner.rs`: UDS and file transport module generation, local runner
  stale scan/spill/watchdog markers, remote file-cell runner source, generated Python syntax
  parse when Python is available.
- `crates/exec/src/code/remote.rs`: private directory command (including real `/bin/sh`
  owner-only check on Unix), env-file quoting, file-RPC auth/malformed/budget/atomic
  owner-only response/blocked terminal params, per-call ship/token hiding/cleanup/exit modes,
  Python-missing error, remote kernel spawn/reuse/reset/death/liveness/cap eviction/tool-set
  separation/owner disposal, deterministic timeout (zero real wait), spawn-failure fail-open,
  error/stale/exit payload mapping.
- `crates/exec/src/code.rs`: real Python state/exception/timeout/sys.exit, helper output,
  stale-module warning once + reload (mtime pinned), deterministic bridge-triggered
  cancellation and pre-cancelled no-spawn path, runner spill full text/raw cleanup/preplanted
  symlink refusal, project/strict cwd + env passthrough, local RPC blocked params/budget,
  fake process-tree `CellAbort`.
- `crates/tools/src/execute_code.rs`: schema, approval metadata, fake backend capping/redaction,
  full spill sanitization/private file/group-bit preservation, stale warning merge/filter,
  interrupted/remote/kernel metadata/timeout/error redaction envelopes, profile env-passthrough
  resolution/provider refusal, supervised-gateway lifecycle guard + inert docs, injectable
  supervision environment markers/profile env pin and inert f-string/neutral-submit cases.
- Existing integration/CLI tests remain green: `crates/tools/tests/execute_code.rs` (6),
  `crates/cli/tests/execute_code.rs` (5).

## Parity notes and documented gaps

- **Remote adapters/wiring**: `RemoteCodeBackend` is an injectable seam over `SandboxRunner`;
  the default registry-built `execute_code` tool still constructs `LocalPythonBackend`.
  Real Docker/SSH/Modal/Daytona/Vercel SDK adapters and automatic backend selection from
  terminal config are not bundled/wired. Remote kernel calls are serialized by a backend gate;
  per-call remote cancellation drops the runner future and cleans the sandbox directory but
  cannot signal an in-flight backend command directly.
- **Remote kernel depth**: no runner-side stdout spill for remote kernels (payload remains
  sized by the remote capture limit), stale warnings are returned in the top-level result
  warning instead of `kernel.warning`, and remote kernel idle reaping runs on the next acquire
  rather than a background reaper thread.
- **Env passthrough**: `terminal.env_passthrough` and profile dotenv resolution are ported;
  skill-registered process-wide passthrough, multiplex secret-scope `scoped_passthrough_additions`
  and local session client toolchain ContextVar overlay are not wired. Hermes-owned `PYTHONPATH`
  stripping, configured repo-root injection, runtime-venv path restore and probe caching are now
  implemented, but producer-owned runtime venv validation (`pm` manifest/selected generation,
  `pyvenv.cfg` layout) is supplied through `PythonPathSettings` rather than discovered by the
  port, and default settings use `HERMES_PROJECT_ROOT`/`HERMES_INSTALL_ROOT` (or checkout root)
  rather than a Python runtime's site-packages. Project-mode interpreter selection now probes
  Python 3.8+ compatibility and skips broken/old venvs.
- **Gateway supervision/lifecycle guard**: launchd/systemd/s6/external/supervised-child marker
  detection, PID-file ownership and profile-name precedence are ported behind injectable seams;
  the port gateway process still does not stamp `_HERMES_GATEWAY=1`, so unmarked deployments use
  the PID-file fallback, and live `launchctl print`/`systemctl show` verification is not probed.
  The inert classifier is a conservative Rust parser (not Python `ast`): f-strings whose
  expressions are all safe are inert, while `assert`, nested format-spec expressions and other
  non-straight-line forms fail closed to the normal scan. Neutral-label `launchctl submit` /
  `bootstrap` and bounded referenced-script recursion are ported; the referenced-script walker is
  exposed as an injectable API but is not invoked by the Python-cell guard (upstream's cell guard
  only scans the cell's direct text too).
- **Windows**: live Windows behavior was not exercised on this host. The watchdog uses a
  parent PID opened with ctypes instead of an inherited native process handle (the Rust port
  forbids `unsafe`), so PID reuse is a theoretical edge; no safe-Rust handle-inheritance seam was
  added beyond the existing env/source helpers. Teardown command shaping and runner source are
  pinned by cross-platform tests.
- **Output**: inline stdout/stderr caps remain byte-based with lossy UTF-8 head/tail cuts;
  spill content is capped in characters as upstream; remote per-call spill is not available.

## Added / moved / deleted files

Added:
- `crates/exec/src/code/env.rs`
- `crates/exec/src/code/lifecycle.rs`
- `crates/exec/src/code/process.rs`
- `crates/exec/src/code/remote.rs`
- `crates/exec/src/code/runner.rs`
- `crates/exec/src/code/supervision.rs`
- `crates/tools/src/web/debug.rs`
- `docs/parity/EXECUTE_CODE_SANDBOX_DEPTH_PARITY.md`
- `docs/parity/SESSION_SEARCH_DEPTH_PARITY.md`

Moved: none. Deleted: none.

Modified (central edits kept narrow): `crates/exec/Cargo.toml` (`base64`, Unix `libc` for
Cargo.lock-allowed dependencies), `crates/exec/src/code.rs` (types, cancellation, spill/stale
collection, PYTHONPATH preparation, supervision/lifecycle exports, module wiring, tests),
`crates/exec/src/code/env.rs` (project interpreter probe, PYTHONPATH/preparation seams and
bounded probe caches), `crates/exec/src/code/lifecycle.rs` (f-strings, launchctl submit,
referenced-script walker), `crates/exec/src/lib.rs` (exports),
`crates/exec/src/remote/mod.rs` (`RemoteRequest.stdin_data`),
`crates/tools/src/execute_code.rs` (supervision/profile seams, injectable environment, tests),
`crates/sqlite/src/session_search.rs` (title resolution), `crates/tools/src/session_search.rs`
(title/echo/profile/discovery depth), `crates/tools/src/web.rs` (policy cache, debug, xAI OAuth
fields, extract metrics), `crates/tools/src/web/{managed,policy,xai,debug}.rs`,
`crates/tools/src/web/{tests,backend_tests}.rs`, `crates/tools/src/dispatcher.rs` (pass live cancel
token + bound session id), `docs/parity/{WEB_TOOLS_DEPTH_PARITY,EXECUTE_CODE_SANDBOX_DEPTH_PARITY}.md`,
`Cargo.lock`.
