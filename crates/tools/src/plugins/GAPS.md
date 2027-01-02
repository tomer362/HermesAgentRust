# Plugin host and external Python worker: scope, parity notes and gaps

This module is a bounded Rust port of the plugin host/runtime parts of the pinned upstream
(`hermes_cli/plugins.py`, `plugins_discovery.py`, `plugins_manifest.py`, `plugins_loader.py`,
`plugins_dispatch.py`, `plugins_context.py`, `plugins_content.py`, `plugin_host.py`,
`plugin_host_wire.py`, `plugin_host_child.py`, `plugin_capabilities.py`, and
`plugin_events.py`).

## Ported in this slice

- **Discovery and manifests**: root `plugin.yaml` / `plugin.yml` / portable `plugin.json`
  discovery under `<profile>/plugins`, one category level (`web/exa`), the same root-category
  skips and identity aliases as the existing `hermes plugins list` CLI discovery. Unknown fields
  warn and are tolerated; newer `manifest_version` warns; static `validate_plugin_dir` covers the
  CLI validation checks plus `manifest_version`, `python_runtime` and runtime license.
- **Discovery seams for project and entry-point plugins**: opt-in project plugins
  (`.hermes/plugins` with `HERMES_ENABLE_PROJECT_PLUGINS`, project > user override on key
  collision) and Python entry-point metadata discovery from `*.dist-info` / `*.egg-info`
  `entry_points.txt` in the `hermes_agent.plugins` group (plus companion
  `hermes_agent.plugin_capabilities` declarations). Entry-point discovery is metadata-only and
  never imports plugin code in the host process. Under `plugins.isolation: host` an entry point
  (`module:attr`) loads in the external Python worker; `PluginHost::discovered_plugins()` exposes
  discovered manifests for the in-process seam without spawning a worker.
- **Manifest `platforms` runtime gating**: `platforms:` parses into `PluginManifest.platforms`
  with upstream aliases (`windows`/`macos` -> `win32`/`darwin`); `PluginHost` filters enabled
  manifests against the current OS family before dependency ordering/worker load and records a
  diagnostic for skipped plugins. Empty `platforms` admits every OS; manifest metadata passed to
  the worker includes the declared list.
- **Selection and ordering**: `plugins.enabled` / `plugins.disabled` (disabled wins), manifest
  name/key/leaf aliases, advisory `requires_plugins` dependency order with missing-dependency
  warnings and cycle fallback to alphabetical order.
- **Explicit enablement**: only `plugins.isolation: host` starts a worker. `in_process` (the
  default) and profiles with no enabled plugins never spawn a process; `PluginHost` reports empty
  tools/hooks and preserves the empty-plugin behavior while still recording discovered manifests.
  `plugins.host.launcher` is applied as an argv prefix.
- **External Python worker protocol**: newline-delimited JSON frames capped at 1 MiB,
  protocol-v1 `hello` handshake with start timeout, per-request timeouts, `cancel` notification
  plus `CancellationToken` cancellation, termination of stalled/timed-out workers, lazy restart
  with reload of previously loaded plugins, and a bounded restart budget per rolling window
  (mirrors upstream `_RESTART_BUDGET` / `_RESTART_WINDOW_SECS`). Secrets never cross errors or
  diagnostics.
- **Fail-closed worker environment**: child starts from an empty env, receives only safe OS
  variables (`PATH`, `HOME`, locale/temp, Windows equivalents, `XDG_*`), `HERMES_HOME`,
  `HERMES_PLUGIN_HOST_PROCESS=1`, `PYTHONDONTWRITEBYTECODE=1`, and manifest-declared
  `requires_env` / `optional_env` / `config_schema` secret `env` names resolved from the profile
  `.env` layers (ambient fallback only for those explicit names). Ambient credentials are not
  inherited wholesale.
- **PluginContext bridge**: `register_tool`, `register_hook`, `register_middleware`,
  `register_command`, `register_skill`, `register_provider`, `register_system_prompt_section`,
  `on_unload`, `has_plugin`, `plugin_id`, `manifest` in the embedded Python worker. Tools/hooks
  and registrations are collected by `load` and callbacks stay in the worker; the host calls them
  by plugin/tool/hook/command name. Callback payload filtering matches upstream signature
  adaptation (declared kwargs only, `**kwargs` gets all); async callbacks/handlers are awaited
  with `asyncio.run`.
- **Bidirectional host requests / facades**: the worker protocol supports nested worker->host
  requests while the host waits on a worker response. `ctx.dispatch_tool(tool_name, args)` calls
  back into the host: the default host dispatcher routes to hosted plugin tools (with a recursion
  limit and an optional per-plugin `plugins.entries.<key>.dispatch_tools` allowlist), and a
  public `HostToolDispatch` seam can supply a native tool dispatcher. `ctx.get_config(key,
  default)` is a read-only host facade over `plugins.entries.<key>.settings` (legacy `config`
  fallback); malformed paths fail closed to the default.
- **Other registration surfaces (host validated)**:
  - `register_middleware(kind, callback)` accepts `tool_request`, `tool_execution`,
    `llm_request`, `llm_execution`; `PluginHost::apply_middleware` chains request middleware across
    loaded plugins (updating `args` / `request` as upstream) and isolates callback failures. The
    native turn loop applies `tool_request` middleware before `pre_tool_call`.
  - `register_command(name, handler, description, args_hint, argument_mode, busy_policy)`
    normalizes and validates slash names, rejects duplicate names across plugins, and
    `PluginHost::execute_command` runs the callback in the worker. The CLI interactive loop
    dispatches plugin commands when no built-in slash command claims the name.
  - `register_skill(name, path, description, frontmatter)` produces a read-only
    `<plugin-name>:<name>` skill. The host canonicalizes the path, requires `SKILL.md`, requires
    it to stay inside the plugin directory (symlink escapes are rejected) and bounds size; the
    CLI attaches plugin skills to `skills_list`/`skill_view` and the skills index. Follow-up:
    `plugin:<namespace>:<skill>` prefix normalization, namespace validation, bundle-context
    sibling banner, stale-entry self-heal errors, known-plugin missing-skill `available_skills`,
    `provenance: "plugin"` usage rows, and the `on_skill_lifecycle` observer/plugin forwarding plus
    `post_curator_run` hook notification are wired through `skills_tool.rs`, `skill_usage.rs` and
    `crates/cli/src/plugin_lifecycle.rs`.
  - `register_provider(name, base_url, key_env, aliases, api_mode, display_name, model)` (and the
    `register_model_provider` alias) registers a data-only provider profile. Profiles are
    validated (http(s) URL, safe name/key env/api mode, unique across owners) and never shadow
    built-ins; the CLI registers them into the provider registry before route resolution and the
    provider registry consults them after configured `custom_providers`.
  - `register_system_prompt_section(id, content, position, max_chars)` validates ids, position,
    and bounded content (32 sections / 8000 chars total); the CLI appends the rendered
    length-framed sections to a new session prompt.
  - `register_auxiliary_task(key, display_name, description, defaults, inherit_from)` collects
    plugin auxiliary task registrations in the worker `load` response; the host validates them
    through `hermes_config::auxiliary_task::build_plugin_auxiliary_task` (reserved/duplicate keys
    become diagnostics, bad bases degrade to no inheritance) and exposes
    `PluginHost::auxiliary_task_registrations()` for the dashboard auxiliary-task routes.
  - `register_redaction_patterns(patterns)` additively registers credential-token regexes with
    the host redactor (validated, source-keyed by plugin, removed on `PluginHost::unload_plugin`,
    reload, and shutdown), `redact_text(text, force=False)` scrubs through the host redactor with
    upstream `file_read`/`secret_file`/strict URL-credential options (profile
    `security.redact_secrets` preference unless forced; host failures fail closed to
    `[redaction-unavailable]`), and `has_capability(capability)` probes host consent
    (`granted_capabilities`, legacy `allow_*` keys, bundled `tools.override`; unknown/error fail
    closed). `PluginHost` exposes all three through nested host requests from the external
    Python worker, and `PluginHost::unload_plugin` runs worker `on_unload` callbacks and drops
    the plugin's host registrations and redaction patterns.
  - **Static isolation audit** (`plugins::isolation`): `audit_plugin_dir` classifies
    host/in_process/portable without importing code (manifest kind, dashboard streaming markers,
    Hermes imports/monkeypatching/direct registry calls, unsupported/skipped ctx methods,
    degraded hooks, model-provider `create_client`, ctx methods). `hermes plugins validate`
    reports it as informational `isolation` JSON/text output like upstream.
- **Bounded Python dependency admission and PM** (`plugins::pm`): reads effective plugin
  Python declarations (manifest `python_dependencies`/`pip_dependencies` or authored
  `pyproject.toml` `[project].dependencies`, `requires-python`, `python_runtime: external`),
  refuses direct URLs/paths/editable specs/control characters, ignores `hermes-agent` self
  references, warns on missing upper bounds and checks `requires-python`; exposes deterministic
  `plan/install/remove/admit/verify` over a profile-local environment (`<profile>/pm/venv`) with
  an injectable `PmRunner`, fail-closed confirmation (`--yes`/`confirmed`), offline/network gate
  (`--offline`/`HERMES_PM_OFFLINE`/`plugins.pm.offline`, `PIP_NO_INDEX=1`), a scrubbed
  environment (safe OS vars, isolated pip config/cache, no ambient credentials), bounded
  process-group timeouts and durable state (`<profile>/pm/state.json`). The external plugin worker
  prefers the profile PM interpreter when the environment exists. `plugins install --yes-deps`,
  `plugins update --yes-deps`, `plugins doctor --install-deps/--yes-deps` and `hermes pm
  plan|install|remove|admit|verify` wire admission/consent gates; non-interactive refusal keeps
  the plugin installed but disabled.
- **Object-taking provider registrars and ctx state/event surfaces** (`worker_entry.py` +
  `host.rs`): `register_image_gen_provider`, `video_gen`, `web_search`, `browser`,
  `terminal_environment`, `secret_source`, `tts`, `transcription`, `delegation`,
  `context_engine`, `context_reference` and `memory_provider` accept live provider objects in
  the worker, return host-validated `PluginObjectProviderRegistration` descriptors (kind, name,
  type, bounded method table, simple attributes) with built-in/cross-plugin collision checks, and
  can be invoked through the bidirectional `provider_call` protocol
  (`PluginHost::call_object_provider`). `ctx.state` provides host-backed durable JSON
  (`state_get`/`state_set`/`state_delete`/`state_keys`, `<profile>/plugin-data/<plugin>/state.json`,
  256 KiB cap, atomic writes); `ctx.subscribe`/`ctx.emit` plus `PluginHost::emit_event` provide a
  bounded in-worker event bus; unsupported ctx methods fail with explicit reasons and
  `register_cli_command` is a warned no-op like upstream's host boundary.
- **Host config write and LLM facades** (`config_facade.rs`, `llm.rs`): `ctx.set_config(key,
  value)` validates plugin-relative keys exactly like upstream `_plugin_relative_segments`
  (traversal, slash/backslash, reserved `model`/`plugins`/`security`/`settings` roots refused;
  `ctx.get_config` uses the same validation), refuses managed installs/managed keys, serializes
  writes across threads/processes (`<profile>/.config.yaml.plugin.lock`), merges into
  `plugins.entries.<plugin>.settings.*` atomically with comment-preserving edits, fails closed on
  malformed `config.yaml` without modifying it, and updates the host's in-memory snapshot.
  `ctx.llm.complete` / `complete_structured` and async siblings route through host request
  `llm_complete`: per-plugin `plugins.entries.<id>.llm` trust flags/allowlists gate provider,
  model, agent-id and profile overrides independently, auxiliary `task` routing allows the
  plugin's own registered tasks and built-in keys only with `allow_task_override`, structured
  inputs encode text/image blocks (bytes as data URLs), structured output strips code fences and
  validates against optional `jsonschema`, and every call goes to an injectable async
  `PluginLlmBackend` behind a bounded timeout. Backend failures/timeouts and missing backends fail
  closed; result shapes carry text/provider/model/agent_id/usage/audit and never credentials.
- **Native media provider bridge** (`media_bridge.rs`): `PluginHost::register_media_providers`
  adapts validated image/video/TTS/transcription object-provider descriptors into native
  `MediaProviderRegistry` trait objects (`generate`, `synthesize`, `transcribe` argument
  mapping; `success=false` envelopes and worker failures become `ProviderFailure`), while
  preserving built-in collision rejection. Robust `__dict__` scalar/JSON attributes (capabilities,
  models, display_name, availability, voice_compatible) are captured in the provider descriptor.
- **Process-group cleanup and timeout-disable semantics**: the external plugin worker and shell
  hooks run in their own Unix process group (`process_group(0)`) and timeout/shutdown cleanup
  signals SIGTERM then SIGKILL to the group (Windows hard kill uses `taskkill /T /F`), reaping
  descendants; `plugins.load_timeout_seconds: 0` and `plugins.hook_callback_timeout: 0` disable
  their deadlines (negative values keep defaults, positive values clamp to 600s), while worker
  start/handshake and tool call deadlines remain bounded.
- **Explicit in-process Python refusal seam** (`plugins::in_process`): `plugins.in_process.enabled:
  true` explicitly requests in-process Python. With no embedded interpreter backend this fails
  closed with an error diagnostic and executes no plugin code (never silently downgrading to the
  external worker); the `in-process-python` crate feature and safe-env/protocol constants define
  the seam for a future embedding backend. The default discovery-only `in_process` behavior is
  unchanged.
- **Tool registration policy and dispatcher bridge**: provider-safe names, built-in name/alias
  reservation with `override=True` + `tools.override` capability grant (or legacy
  `allow_tool_override: true`), optional per-plugin allowlist, duplicate/cross-plugin collision
  skipping, effect (`read_only` / `workspace_write` / `external`) and `requires_approval`
  metadata, `trust: untrusted` forcing approval for non-read-only tools. `PluginTool` attaches to
  `Tools` through `with_plugin_tools`, appears in definitions, participates in `prepare`,
  `approve_external` (fail-closed when approval-required) and `invoke`, and can replace a
  built-in slot only when the override was granted.
  `PluginToolRegistration`, aggregated by `PluginHost::toolset_default_platforms` using the
  upstream union/everywhere rule; `plugin_tools_for_platform`, `attach_host_to_tools` and
  `attach_profile_plugins` filter plugin tools per platform and attach read-only plugin skills
  to `Tools` for gateway/RPC/ACP turns.
- **Shared profile hook runtime and host lifecycle wiring**: `plugins::ProfileHookRuntime`
  composes the external plugin host (plugin callbacks in load order) with the shell-hook layer
  (config order), exposes `attach_tools` / `turn_hook_layers` / `invoke_hook`, and is used by
  the CLI chat/one-shot path (`memory_host::attach` also adds shell hooks), gateway API turn
  preparation, the messaging `AgentTurnRunner` (shared per profile), and RPC `ProfileBackend`
  (which ACP and desktop RPC hosts share; `hermes acp --accept-hooks` reaches the shell layer).
  Native turns receive pre/post tool-call and pre/post LLM-turn hooks through `Tools::with_turn_hooks`;
  gateway lifecycle hooks wire `pre_gateway_dispatch` (skip/rewrite before auth),
  `post_gateway_admission` (`handled`/`reply` consume), `pre_command` (observer), session
  `on_session_finalize`/`on_session_reset` and `agent_loop_stopped`; RPC session/command
  events wire `on_session_open` (create/resume), `pre_command`, `on_session_finalize`
  (finalize messages returned by `session.close`), `on_session_delete` and
  `agent_loop_stopped`. Errors/timeouts are isolated per callback/component; plugin `pre_tool_call`
  fails closed.
- **Shell hooks runtime**: `plugins::shell_hooks` parses `hooks:` (shared with
  `hermes hooks list|test|revoke|doctor`), enforces per-`(event, command)` allowlist consent or
  `HERMES_ACCEPT_HOOKS` / `hooks_auto_accept`, honors `HERMES_SAFE_MODE`, runs commands with a
  bounded timeout and JSON stdin payload, and parses Hermes/Claude-Code response dialects
  (`action`/`decision` block/modify/approve, exit code 2 blocks `pre_tool_call`, `fail_closed`
  blocking on spawn error/timeout/bad output, `pre_llm_call` context/block). Observer failures
  fail open; shell hooks never block a missing allowlist entry. Tool matchers use fullmatch regex
  with literal fallback, matching upstream.
- **Provider account-usage hook**: `PluginHost::fetch_account_usage_hook(provider, base_url,
  api_key)` dispatches the `fetch_account_usage` lifecycle hook with the provider slug plus
  optional route credentials through the same isolated `invoke_hook` path (plugin load order,
  per-plugin timeout/error isolation). The CLI `hermes usage` fallback and the dashboard
  background `UsageWarmer` fallback (`HookUsageFetcher`) parse the returned JSON snapshots
  through `hermes_providers::usage_windows::hooks` (bounded windows/results and an injectable
  runner seam).
- **Lifecycle hook dispatch and native turn-loop wiring**: `invoke_hook` /
  `invoke_hook_with_cancel` iterate plugins that registered a hook in load order, isolate
  callback failures per plugin, treat observer hooks fail-open, and fail closed
  (`{"action":"block",...}`) for `pre_tool_call` on callback error, timeout or cancellation.
  `PluginHost` implements `hermes_runtime::TurnHooks`; `Tools::with_turn_hooks` attaches it so the
  native `run_turn` loop fires `on_session_start` (first turn), `pre_llm_call` (context injection
  and block), `pre_tool_call` (modify/block/approve directives), `post_tool_call`,
  `transform_tool_result`, `post_llm_call`, and `on_session_end`. `pre_tool_call` blocks become a
  normal tool error result and `pre_llm_call` blocks end the turn with `TurnError::Blocked`.
- **CLI package depth**: `hermes plugins install` supports local directories, local ZIP archives,
  Git URLs / `owner/repo[/subdir]` / GitHub browser URLs, catalog pins and `--ref` exact commit
  pins (depth-1 shallow clone, blobless + sparse checkout for subdirs, `plugins.clone_timeout_seconds`
  bound, HEAD verification, credential scrubbing, safe tree staging, symlink rejection, file/size
  caps, manifest_version/update_url validation, bounded static scan gate, blocked-removed check
  with `--allow-removed`, install metadata + catalog sidecar written under a cross-process
  metadata lock).
  `hermes plugins update` handles local/archive refresh, Git autostash `git pull --ff-only`,
  catalog re-pins with annotated-tag peeling and widening-surface consent, feed `artifacts.git`
  or digest-checked `artifacts.bundle` updates, user-file carrying, tracked-edit backups and
  rollback-safe publication; `update` without a name plans/moves updates (`--yes`/TTY prompt).
  `hermes plugins check-updates`, `adopt` and `trust-update-url` cover provenance/feed/git
  ls-remote checks, self-cloned adoption and saved-tag trust. `search`/`browse`/`info` read local
  `plugin-catalog/*.yaml` plus an injectable live JSON catalog (`entries` + `removed`), with
  gzip decoding, platform/`requires_hermes` validation, kill-list union and the full catalog
  metadata shape (`image`, `screenshots`, `readme`, `title`, `onboarding`, `default`,
  `known_issues`). `hermes plugins doctor` reports static validation findings and checks
  Python dependency satisfaction via the probe interpreter's distribution metadata; `validate`
  adds manifest_version/python_runtime/python deps/update_url/platforms/requires_plugins/hooks/
  builtin-collision/scan checks. `pack show|install|export` validate exact-SHA packs, resolve
  catalog names, gate review/confirmation, fan out pinned installs, seed non-secret config,
  export from install metadata source/revision (subdir included) with git-checkout fallback, and
  report partial failures. Discovery skips foreign-harness, dunder cache and installer staging
  directories in both the CLI and host runtime. Deterministic catalog/git/archive/download seams
  are documented in `docs/parity/PLUGINS_CLI_PARITY.md`.

### Host/hook/tool-contract depth slice 4

- **Shell-hook live sync and persisted consent** (`shell_hooks.rs`): `ShellHookHooks` now
  persists `--accept-hooks` / env / `hooks_auto_accept` consent into the profile
  `shell-hooks-allowlist.json` under a cross-process lock (`record_approval`, atomic rename,
  `approved_at` + `script_mtime_at_approval`), and long-lived layers re-sync config and allowlist
  on the upstream 30-second cadence (`DEFAULT_RESYNC_SECONDS`, `resync_if_due`,
  `from_config_with_interval`). Added/approved/revoked/removed hooks take effect without a
  restart; malformed `hooks:` entries and unreadable/corrupt allowlists add but never disarm
  existing guards; successful allowlist writes may be revoked by clearing the record; in-memory
  unsaved consent ends when a hook leaves the config.
- **Hook transforms and auxiliary observers**: `PluginHost::transform_llm_output` (first
  non-empty string wins), `transform_terminal_output` (first string wins) and
  `pre_verify_continue_message` implement the upstream directive shapes. The native `run_turn`
  loop applies `transform_llm_output` before persisting/returning the assistant reply, and the
  dispatcher applies `transform_terminal_output` to terminal tool results. A
  `TurnHooksAuxiliaryObserver` bridge delivers `pre_auxiliary_call`/`post_auxiliary_call` off-path
  from the sync auxiliary-call observer to the async hook chain; CLI interactive and RPC
  `auxiliary_task_client` attach it when a turn-hook chain is available. `ProfileHookRuntime`
  implements `TurnHooks` as one chain.
- **PluginContext registrations**: `register_cli_command` is a real worker registration with
  host validation/collision checks (`cli_command_registrations`, `execute_cli_command`
  invoking `handler_fn(raw_args)`; `setup_fn` metadata is preserved but argparse setup cannot be
  projected into the host's clap parser), `register_automation_blueprint` validates and
  namespaces blueprints `<plugin>:<key>` (`plugins::blueprints`,
  `automation_blueprint_registrations`), `register_session_env` validates names (`HERMES_*`
  reserved, cross-plugin collision checks) and resolves values per `session_id` through the
  worker (`session_env_registrations`, `session_env_names`, `resolve_session_env`, fail-open and
  filtered to declared names), and callable `register_system_prompt_section` callbacks are kept
  in the worker and evaluated at prompt render time with session info
  (`system_prompt_sections_with_session`, `system_prompt_sections_text_with_session`; empty/
  reserved/oversize results are skipped with diagnostics; CLI chat supplies session/model
  info). The static isolation audit no longer treats `register_cli_command` as a skipped method.
- **Portable package adaptation** (`plugins::portable`): portable `plugin.json` packages load
  without spawning the Python worker: the v1 manifest schema/name/field shapes are validated,
  in-root `skills/<name>/SKILL.md` skills (frontmatter constraints, 1 MiB cap, containment,
  namespace slug) register through the same host skill registry, and `mcp.json` stdio/
  streamable-http servers translate to native config maps with `${PLUGIN_ROOT}`/
  `${PLUGIN_DATA}` containment, reserved-env/command/URL/header validation, extension
  `trust: untrusted` and `timeout` fields, and cross-plugin name collision rejection
  (`mcp_server_registrations`). Malformed individual skills/servers are skipped with diagnostics.
- **Runtime manifest gate and tool contract**: `requires_hermes` is version-gated at host load
  (`HERMES_VERSION` override or crate version; invalid or unsatisfied specs skip the plugin with
  a diagnostic) using shared manifest version helpers. `register_tool` metadata now carries
  `max_result_size_chars` (clamped to the 2M host cap and applied to model-facing results) and
  static/callable `deadline_floor` (`PluginTool::deadline_floor`,
  `PluginHost::deadline_floor_for_tool`; callable declarations evaluate against call arguments
  and malformed/raising declarations degrade to no floor). Direct `PluginTool::call_for_model`
  applies closed-schema unknown-argument refusal before dispatch. `hermes plugins show` prints
  the static isolation `Runs in:` status (`plugin host` / `refused (plugins.isolation: host)` /
  `Hermes process` plus the audit summary).

### Host/hook/PM depth slice 5

- **Native turn-loop hook fire-sites** (`crates/runtime/src/native_hooks.rs`): the `run_turn` loop
  now fires `pre_api_request` / `post_api_request` around each successful provider attempt
  (`pre_api_request` before `Model::reply`, response shape/finish reason/usage/duration after it)
  and `api_request_error` on a failed attempt, with route (`model`/`provider`/`base_url`) and
  session/platform metadata and bounded error text. Approval decisions in `execute_tools` fire
  observer-only `pre_approval_request` / `post_approval_response` with tool/description/pattern
  key, surface and outcome (`ToolDispatcher::approval_hook_details` / `approval_hook_surface`
  expose the native description in `Tools`). After `verification_stop_nudge` declines, the stop
  gate fires `pre_verify` with `session_id`/`platform`/`model`/`coding`/`attempt`/
  `final_response`/`changed_paths` (from `ToolDispatcher::turn_changed_paths` and
  `verify_coding_context`) and continues the turn on a `continue`/`block` directive bounded by
  `agent.max_verify_nudges` (`ToolDispatcher::max_verify_nudges`). Committed automatic and
  micro compactions fire `post_compaction` with kind/reason/before-after tokens/messages removed.
  `PluginHost::pre_verify_continue_message` shares the runtime directive parser. Payloads are
  JSON-safe and bounded; hook failures remain isolated by the host/shell-hook layers.
- **PM receipts, doctor/gc, plugin package installs and Node sidecar** (`pm.rs`,
  `pm_receipt.rs`, `pm_cmd.rs`, `plugin_pm.rs`): every executed PM plan (install/update/remove/
  verify, including gate refusals) writes a schema-1 sync receipt to
  `<profile>/logs/update_receipts/` (`latest.json` plus rotated `pm_*.json`, keep 20) with steps,
  outcome/exit code, warnings and refusal detail. `hermes pm status` prints the latest receipt;
  `hermes pm doctor [--json]` reports state/lock parse errors, owner hash mismatches, lock/state
  drift, invalid requirements, interpreter availability, environment path mismatches and stale
  temp files without mutating state; `hermes pm gc --yes [--json]` removes stale PM/receipt
  atomic-write temp files. Authored `pyproject.toml` plugin packages (`pyproject_installs`) now
  add a deterministic `install_plugin_package` step (`pip install --no-deps <plugin dir>` after
  requirements, before verification) and no longer count as a dependency-free no-op in install/
  update/doctor consent gates; package-only plugins require consent and install offline when
  `--offline` is set. Plugin `package.json` sidecars run `npm ci` when a regular
  `package-lock.json` exists (otherwise `npm install --no-audit --no-fund`) in the plugin's own
  directory with the scrubbed PM environment plus isolated `NPM_CONFIG_CACHE`; consent is a
  separate `plugins install --yes-node` question (interactive TTY prompt otherwise), failures
  warn and never block the Python path, and `HERMES_PM_NPM` injects the npm executable for tests.

### Host/hook/PM depth slice 6

- **Streaming and subagent hook fire-sites** (`native_hooks.rs`, `runtime/src/lib.rs`,
  `runtime/src/subagent.rs`): provider attempts fire `on_stream_start` before `Model::reply`,
  `on_stream_delta` for each streamed text delta (and for reasoning deltas only when
  `plugins.stream_reasoning_deltas` is enabled; `TurnHooks::stream_reasoning_deltas` propagates
  through `ProfileHookRuntime`/`CompositeTurnHooks`), and `on_stream_end` with final text,
  `finished` and bounded error text on success/failure. Tool-call content fires
  `on_interim_message` (`already_streamed` reflects whether text was already streamed). Payloads
  carry `turn_id`/`iteration`/`session_id`/`model`/`provider`/`surface` and are bounded.
  Delegated children fire `subagent_start` (parent/child session and subagent ids, role, goal)
  and `subagent_stop` (summary, status, metadata-only tool-call history, duration) through the
  `SubagentHost::invoke_hook` seam; `DelegationHost` attaches the profile's shared hook chain
  (wired from CLI/RPC/gateway options) and force-redacts `child_summary` and tool-input targets
  before plugin callbacks.
- **`pre_transcription` hook** (`speech.rs`): `TranscribeAudio::with_hook_runtime` receives the
  shared hook chain from `Tools::with_turn_hooks`; after provider resolution and before any
  backend, `pre_transcription` receives file path/provider/model/language/prompt/source and may
  override `model`/`language`/`prompt` field-by-field in registration order (last writer wins;
  `file_path` read-only, unknown/non-string fields ignored, empty language/prompt clear the
  override). The `transform_api_error_classification` payload builder and run-all-then-pick-first
  result sanitizer/`PluginHost::transform_api_error_classification` helper are implemented; slice 7
  wires the provider credential-pool classifier (and its model clients) to invoke the hook.
- **Child-spawn session env injection** (`TurnHooks::resolve_session_env`/`session_env_names`,
  `terminal.rs`, `execute_code.rs`, `exec` crate): the shared hook chain resolves
  `ctx.register_session_env` values at spawn time for terminal foreground/background commands
  (`CommandSpec`/`SpawnOptions` `env`/`env_remove`, local/PTY/Docker/SSH env handling) and
  `execute_code` session kernels (`CodeRequest.env_passthrough`/`env_unset`; inherited names are
  removed after env scrubbing). Shell snapshots exclude declared plugin session-env names so a
  shared session shell never restores a previous session's value; `None` values unset inherited
  names.
- **Locale registration APIs** (`worker_entry.py`, `host.rs`, `rpc/src/i18n.rs`):
  `ctx.register_locale(lang, source, endonym=..., rtl=..., surface=...)` and
  `ctx.register_locale_dir(path, metadata=...)` accept mappings or YAML files under the plugin
  directory (canonical containment, regular-file/1 MiB cap, parse diagnostics), validate language
  ids (`en`/`pt-br`/`zh-hant`) and `core`/`tui`/`desktop` surfaces, and merge layers in load
  order. Manifest-only `provides_locales` packs load without Python/a worker (endonym/rtl from
  `provides_locales` entries, missing declared files warn). `PluginHost::locale_registrations`/
  `locale_messages` expose the merged catalogs and RPC `i18n.languages`/`i18n.catalog` merge the
  loaded host's dynamic layers with static manifest packs and profile overlays.
- **PM package lifecycle, Node refresh, mirror and release-age policy** (`pm.rs`,
  `plugin_pm.rs`, `plugins_cmd.rs`): `PythonDeclaration.package_name` records the authored
  `pyproject.toml` distribution (falling back to the manifest name); `PmOwnerState`/`PmLockOwner`
  track `plugin_package` and doctor reports lock/state package drift. Remove (and `plugins remove`
  cleanup) uninstalls recorded requirements and the plugin package; update uninstalls a stale
  old package name or clears the package when packaging is dropped and refreshes the newly built
  package. `plugins update --yes-node` (or an interactive TTY prompt) refreshes a plugin-local
  Node sidecar after a successful update; non-interactive updates without consent warn and never
  block the Python path. PM child envs forward a validated allowlist of PyPI mirror knobs
  (`PIP_INDEX_URL`, `PIP_EXTRA_INDEX_URL`, `PIP_TRUSTED_HOST`, `PIP_CERT`, `PIP_CLIENT_CERT`,
  `PIP_PROXY`, `PIP_TIMEOUT`, `PIP_RETRIES`, with `UV_INDEX_URL` bridged when pip has no index)
  and `NPM_CONFIG_REGISTRY` for Node; `plugins.pm.index_url`/`extra_index_url`/`trusted_host`/
  `npm_registry` seed those values through the scrubbed env. `plugins.pm.release_age_days` /
  `HERMES_PM_RELEASE_AGE_DAYS` (1..=3650; 0 disables) adds pip
  `--uploaded-prior-to=<now - days>` to resolution commands (deterministic clock seam on
  `PmOptions`).

### Host/hook depth slice 7

- **Gateway platform-boundary events** (`crates/gateway/src/platform.rs`, `router.rs`, `telegram.rs`,
  `discord.rs`, `serve.rs`): `Platform::attach_platform_event_handler` and
  `GatewayRouter::attach_platform_event_hooks` attach every served adapter's normalized
  `{platform, event_type, payload}` observer to `gateway_platform_event`; the router re-authorizes
  the extractor-supplied `SessionSource` through the profile auth chain before invoking the hook
  chain (fail-closed, observer-only). Telegram `edited_message`/`message_reaction` envelopes reach
  the generic hook boundary alongside the existing typed handler; Discord now normalizes
  `message_edited`, `message_deleted` (bounded author cache; uncached deletions and bot/automated
  events drop), `thread_created` and `thread_renamed` (rename-only, owner-authorized) from gateway
  dispatch events. `handle_platform_event` exposes a direct async seam for hosts/tests.
- **Prompt/human-input observers** (`gateway/src/prompt_hooks.rs`, `tools/src/prompt_hooks.rs`,
  `approval.rs`, `clarify.rs`, `router.rs`, `api_server/`): `ApprovalRegistry` and
  `ClarifyRegistry` accept an injectable `PromptHookObserver` and fire
  `on_human_input_request`/`on_human_input_resolved` and
  `on_session_prompt`/`on_session_prompt_settled` exactly once per opened prompt (coalesced
  followers share the leader prompt; resolve/deny/timeout/withdraw/clear/dropped-waiter paths all
  settle once, with `prompt_id`/`request_id` matching). Payload builders force-redact every string
  in `prompt` and `params` with the approval redactor and never include answers.
  `RuntimePromptHookObserver` queues both hook pairs in order on one background worker;
  `LazyProfileHookRuntime` lazily loads the shared profile plugin/shell-hook chain for the API
  server state. Router/API-server registries carry the observer automatically; CLI interactive and
  RPC/ACP prompt adapters (`StdinPrompt`, `StdinClarifyPrompt`, `ClientApprovalPrompt`,
  `ClientClarifyPrompt`, MCP prompt surfaces) are wrapped by `HookedApprovalPrompt` /
  `HookedClarifyPrompt` using `Tools::turn_hook_handle` when a hook chain is attached.
- **Provider error-classification hook** (`providers/src/pool/{classifier,binding}.rs`,
  `providers/src/model.rs`, `tools/src/plugins/host.rs`): `ErrorClassificationHook` and
  `classify_failure_with_hook` run `transform_api_error_classification` before the built-in
  credential-pool classifier (payload from
  `hermes_runtime::native_hooks::build_error_classification_payload`, result sanitized through
  `error_classification_override`); a valid first override sets the pool `Failure` reason/hints and
  an invalid result falls through to the built-in verdict. `Binding` carries the optional hook in
  `recover`/`recover_error`; `PluginHost` implements the trait; CLI one-shot/interactive, gateway
  API turn and RPC model builders attach the loaded host's hook to their pool-leased `ChatModel`.

## Port-specific policy extensions

- `plugins.entries.<key>.allowed_tools` (list): when present, only listed plugin tools register;
  an empty or malformed list is default-deny. Upstream has no equivalent per-plugin tool
  allowlist (only `mcp_allowlist` for plugin-to-MCP calls).
- `plugins.entries.<key>.dispatch_tools` (list): optional allowlist for `ctx.dispatch_tool`; when
  present only listed tool names may be invoked, malformed values deny every dispatch.
- `plugins.entries.<key>.trust: untrusted`: marks non-read-only plugin tools approval-required.
  Upstream plugins are full-trust unless the user/operator grants capabilities; this is a
  conservative port policy for the bounded host.
- Tool metadata `effect`, `read_only`, `requires_approval`, `override` and `default_platforms`
  are accepted as keyword arguments by the worker's `register_tool` wrapper; other upstream
  `register_tool` arguments are accepted/ignored where they do not apply out of process.
- Plugin provider registration is a data-only `ctx.register_provider(...)` shim rather than
  upstream's Python `providers.register_provider(ProviderProfile)` object flow. Built-in provider
  names/aliases are reserved and plugin profiles cannot shadow them.
- Plugin skills are read-only and constrained to the plugin directory's `SKILL.md`; upstream
  accepts any readable path and plugin skills are not editable with `skill_manage`.
- `register_tool(default_platforms=...)` is captured by the worker, stored on
  `PluginToolRegistration`, and aggregated by `PluginHost::toolset_default_platforms` using the
  upstream union/everywhere rule; `plugin_tools_for_platform` and `attach_profile_plugins` filter
  plugin tools per platform and attach read-only plugin skills to `Tools` for gateway/RPC turns
  (gateway `PreparedGatewayTurn` and RPC `Prepared` retain the host for the turn).

## Gaps (not ported / intentionally bounded)

- **In-process Python plugins**: no Python embedding in the Rust process. Default
  `plugins.isolation: in_process` records discovered manifests but does not execute Python
  plugins; an explicit `plugins.in_process.enabled: true` request is refused with an error
  diagnostic (see `plugins::in_process`), and only `host` executes plugins. A future embedding
  backend would have to implement the documented safe-env/protocol seam. Bundled Python plugins
  and their Rust equivalents are not loaded through this runtime. Project and entry-point
  discovery seams exist in the host; `hermes plugins list` includes entry-point metadata but not
  project plugins.
- **Full bidirectional host protocol**: object providers are registered as validated descriptors,
  can be invoked through `PluginHost::call_object_provider`, and media providers now bridge into
  the native `MediaProviderRegistry`; class/ABC adaptation and direct wiring of plugin provider
  objects into the native web/browser/secret/memory/delegation registries remain unimplemented
  (their native traits are synchronous or closed enums). `ctx.llm` and `ctx.set_config` are
  implemented with injected backend/config seams; callable references, session RPC, `spawn_task`,
  `call_mcp`, message injection, cards and approval transports remain unimplemented; the worker
  rejects unsupported `ctx` attributes with a clear error. `ctx.dispatch_tool` supports hosted plugin tools or an injected `HostToolDispatch` native
  seam; no production host currently installs a native dispatcher (the seam is tested), and
  `tool_execution`/`llm_execution` middleware plus `llm_request` middleware application to
  provider request bodies remain host APIs without a native provider call site (`tool_request`
  middleware is applied by the native turn loop).
- **Other PluginContext registration surfaces**: dashboard API routes and top-level
  `hermes <plugin-command>` clap parser projection (CLI commands are host-registered and
  executable via `execute_cli_command`) remain unported; `ctx.register_locale` /
  `register_locale_dir` and manifest-only `provides_locales` packs are ported (slice 6) and the
  resolved session env is now injected into terminal/execute_code subprocesses. Portable
  skills/MCP, callable session prompt sections, CLI commands, automation blueprints and session
  env registrations are ported in the slice above. Ported
  registration surfaces include redaction patterns, `register_auxiliary_task`,
  `register_system_prompt_section`, middleware, commands, skills, data providers, object provider
  descriptors, `ctx.state`/events, `ctx.get_config`/`ctx.set_config`, `ctx.llm` and
  `ctx.dispatch_tool`. Plugin static isolation
  audit is line-based (no Python AST) and cannot report unparseable Python files like upstream's
  SyntaxError note; unload cleanup of redaction patterns and per-plugin host unload are ported
  (`PluginHost::unload_plugin`), while live class/ABC adaptation of provider proxies remains
  bounded to worker-side descriptors.
- **Hook integration coverage**: the native `run_turn` loop fires the documented pre/post tool,
  pre/post LLM-turn and session hooks through `TurnHooks`, plus `pre_api_request`/
  `post_api_request`/`api_request_error` around each turn provider attempt, observer-only
  `pre_approval_request`/`post_approval_response` around native approval decisions, `post_compaction`
  on committed auto/micro compaction, and the `pre_verify` stop-gate loop after verify-on-stop
  (bounded by `agent.max_verify_nudges` and changed paths). CLI/gateway/RPC/ACP turns load
  `ProfileHookRuntime` (plugin host + shell hooks) into their model routes. Gateway messaging
  lifecycle hooks (`pre_gateway_dispatch`, `post_gateway_admission`, `pre_command`,
  `gateway_platform_event`, `on_human_input_request`/`resolved`, `on_session_prompt`/`settled`,
  `on_session_reset`/`on_session_finalize`, `agent_loop_stopped`), RPC lifecycle hooks
  (`on_session_open`, `pre_command`, `on_session_finalize`, `on_session_delete`,
  `agent_loop_stopped`) and ACP lifecycle hooks (`on_session_open` on
  new/load/resume/fork, `pre_command` for local slash commands, `on_session_finalize` on
  disconnect) are wired. `transform_llm_output` and `transform_terminal_output` are wired to the
  native turn loop/dispatcher, and `pre_auxiliary_call`/`post_auxiliary_call` reach the hook chain
  through the auxiliary observer bridge in CLI interactive and RPC clients. Streaming hooks
  (`on_stream_start`/`on_stream_delta`/`on_stream_end`/`on_interim_message`), `subagent_start`/
  `subagent_stop` and `pre_transcription` are wired to native call sites (slice 6),
  `transform_api_error_classification` is invoked by the provider credential-pool classifier with
  the loaded host hook attached to CLI/gateway/RPC model clients, and gateway prompt registries
  fire the human-input/session-prompt observer pairs with shared CLI/RPC prompt wrappers (slice
  7). Remaining hooks such as kanban task/worker/dispatch-tick events, cron-adjacent observers
  and `on_room_member_activity` are not wired to native call sites (host dispatch can be called
  directly), and API-request hooks cover native turn attempts rather than auxiliary calls (which
  use `pre/post_auxiliary_call`). Gateway API server turns still load the runtime per turn while
  the messaging runner shares one lazily (prompt observers use a lazy profile runtime in the API
  server state); shell hooks re-sync config/allowlist on a 30-second cadence and
  `--accept-hooks` consent is persisted to the allowlist (the gateway itself has no periodic
  housekeeping loop calling `invoke`, so sync happens lazily on the next hook invocation). Desktop
  is covered through the RPC `ProfileBackend` seam; there is no standalone desktop shell host.
- **Python dependency installation/admission and package manager** (`pm/*`): the bounded native
  subset (declaration admission, plan/install/update/remove/list/admit/verify over
  `<profile>/pm/venv`, profile-local state + `lock.json` requirement hashes, offline/confirmation/
  safe-env gates, pip-based commands, pyproject plugin package installs/uninstalls, PM sync
  receipts + `pm status`/`doctor`/`gc`, consent-gated Node sidecar `npm ci`/`npm install` with
  update refresh, validated PyPI/npm mirror env forwarding and bounded pip release-age policy)
  is implemented; upstream uv workspace members/generation environments, core lock
  closure/`uv.lock` sync, plugin eviction/rollback generations and PM bundle/env/repair/lock
  commands remain gaps.
  Full upstream security scanner patterns, capability consent UI, auto-update gateway
  cadence/auto-apply ticks beyond the boot pass, full upstream scanner context heuristics, a
  default remote catalog URL remain gaps (details in `docs/parity/PLUGINS_CLI_PARITY.md`). The
  catalog live cache/TTL/backoff, gzip response cap and newer-pin merge are implemented via
  `HERMES_PLUGIN_CATALOG_URL`; the core-override/private-import audits are bounded static
  analyzers rather than a Python AST. Project plugins (`HERMES_ENABLE_PROJECT_PLUGINS=1`) are
  now listed and override user plugins by key.
- **Manifest gates bounded**: `requires_hermes` is now version-gated at host load using the
  shared version helpers (`HERMES_VERSION` override) and `platforms` remains enforced; runtime
  `python_dependencies` admission/install is still surfaced through PM/CLI rather than automatic
  at load, and `kind` special discovery (`model-provider`, `exclusive`, `platform`) is not routed
  to dedicated loaders. Portable `plugin.json` skills/MCP adaptation now loads without the Python
  worker; manifest-only `locales` packs and dynamic `register_locale`/`register_locale_dir`
  catalogs are ported (slice 6), while desktop extension declarations beyond trust/timeout remain
  bounded.
- **OS isolation/sandboxing**: the worker receives a filtered env and can run under a configured
  launcher prefix; worker/shell-hook/PM cleanup now terminates Unix process groups (SIGTERM then
  SIGKILL) and Windows hard kills use `taskkill /T /F`, but this crate still does not create a
  container/seccomp/namespace sandbox.
- **Timeouts**: `plugins.load_timeout_seconds: 0` and `plugins.hook_callback_timeout: 0` disable
  the request/callback deadline (negative values keep defaults, positive values clamp to 600s);
  tool calls, worker start/handshake and PM commands remain bounded by their own deadlines.
  Invalid/negative timeout values silently fall back to defaults in this bounded port.
- **CLI presentation**: existing `hermes plugins` list/show/enable/disable/config/capabilities/
  validate/idle-tasks behavior is preserved; `plugins show` now prints the static isolation
  `Runs in:` line. Full host status reporting beyond the static audit remains bounded.
- **Tool result normalization**: model-facing results are bounded to the default 2M chars (or
  the tool's `max_result_size_chars`), errors are sanitized, closed-schema unknown arguments are
  refused before dispatch, and static/callable `deadline_floor` metadata is bridged; built-in
  tool argument warning/coercion stays in the existing `arg_validation`/dispatcher layer.
