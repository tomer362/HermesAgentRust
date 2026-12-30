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
    the host redactor (validated, source-keyed by plugin, removed on host shutdown) and
    `redact_text(text, force=False)` scrubs through the host redactor using the profile's
    `security.redact_secrets` preference unless forced. `PluginHost` exposes both through nested
    host requests from the external Python worker.
  - **Static isolation audit** (`plugins::isolation`): `audit_plugin_dir` classifies
    host/in_process/portable without importing code (manifest kind, dashboard streaming markers,
    Hermes imports/monkeypatching/direct registry calls, unsupported/skipped ctx methods,
    degraded hooks, model-provider `create_client`, ctx methods). `hermes plugins validate`
    reports it as informational `isolation` JSON/text output like upstream.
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

- **In-process Python plugins**: no Python embedding in the Rust process. `plugins.isolation:
  in_process` records discovered manifests but does not execute Python plugins; only `host` does.
  Bundled Python plugins and their Rust equivalents are not loaded through this runtime. Project
  and entry-point discovery seams exist in the host; `hermes plugins list` includes entry-point
  metadata but not project plugins.
- **Full bidirectional host protocol**: provider object proxies, class/ABC adaptation, callable
  references, `ctx.state`, `ctx.llm`, session RPC, `spawn_task`, `call_mcp`, message injection,
  cards and approval transports are not implemented; the worker rejects their `ctx` attributes
  with a clear error. `ctx.dispatch_tool` supports hosted plugin tools or an injected
  `HostToolDispatch` native seam; no production host currently installs a native
  dispatcher (the seam is tested), and `tool_execution`/`llm_execution` middleware plus
  `llm_request` middleware application to provider request bodies remain host APIs without a
  native provider call site (`tool_request` middleware is applied by the native turn loop).
- **Other PluginContext registration surfaces**: system prompt callable session-info evaluation
  (callables are evaluated at load with an empty mapping), session env resolvers, locales,
  event bus `emit`/`subscribe`, object-taking provider registrars (image/video/web/browser/TTS/
  STT/memory/context engine/delegation/secret source/terminal env), dashboard APIs, CLI commands
  (`register_cli_command`), portable package skills/MCP adaptation and
  `register_automation_blueprint` remain unported. Ported registration surfaces include
  `register_redaction_patterns`/`redact_text`, `register_auxiliary_task`, `register_system_prompt_section`,
  middleware, commands, skills, providers and `ctx.get_config`/`ctx.dispatch_tool`. Plugin static
  isolation audit is line-based (no Python AST) and cannot report unparseable Python files like
  upstream's SyntaxError note; unload cleanup of redaction patterns runs at host shutdown
  (per-plugin unload is not exposed by this bounded host API).
- **Hook integration coverage**: the native `run_turn` loop fires the documented pre/post tool,
  pre/post LLM-turn and session hooks through `TurnHooks`, and CLI/gateway/RPC/ACP turns load
  `ProfileHookRuntime` (plugin host + shell hooks) into their model routes. Gateway messaging
  lifecycle hooks (`pre_gateway_dispatch`, `post_gateway_admission`, `pre_command`,
  `on_session_reset`/`on_session_finalize`, `agent_loop_stopped`), RPC lifecycle hooks
  (`on_session_open`, `pre_command`, `on_session_finalize`, `on_session_delete`,
  `agent_loop_stopped`) and ACP lifecycle hooks (`on_session_open` on
  new/load/resume/fork, `pre_command` for local slash commands, `on_session_finalize` on
  disconnect) are wired; remaining hooks such as API-request, streaming,
  gateway platform-event, approval, kanban, cron, auxiliary-call, `pre_verify` transforms and
  `transform_terminal_output`/`transform_llm_output` are not wired (host dispatch can be called
  directly). Gateway API server turns load the runtime per turn while the messaging runner
  shares one lazily; shell hooks have no 30-second live config/allowlist sync and
  `--accept-hooks` auto-consent is process-local (not persisted to the allowlist). Desktop is
  covered through the RPC `ProfileBackend` seam; there is no standalone desktop shell host.
- **Python dependency installation/admission and package manager** (`pm/*`), full upstream
  security scanner patterns, capability consent UI, auto-update gateway cadence/auto-apply
  ticks beyond the boot pass, full upstream scanner context heuristics, a default remote catalog
  URL, in-process Python plugins and acquisition/installation of Python dependencies remain gaps
  (details in `docs/parity/PLUGINS_CLI_PARITY.md`; `plugins doctor` now reports unsatisfied
  requirements, but installation is still not ported). `plugins install --yes-deps` is still
  refused. The catalog live cache/TTL/backoff, gzip response cap and newer-pin merge are implemented via
  `HERMES_PLUGIN_CATALOG_URL`; the core-override/private-import audits are bounded static
  analyzers rather than a Python AST. Project plugins (`HERMES_ENABLE_PROJECT_PLUGINS=1`) are
  now listed and override user plugins by key.
- **Manifest gates not enforced at runtime**: `requires_hermes` syntax is validated but not
  version-gated (the port's version axis differs); `python_dependencies` are surfaced only and
  never installed; `kind` special discovery (`model-provider`, `exclusive`, `platform`) is not
  routed to dedicated loaders; portable `plugin.json` packages are discovered/listed but their
  skills/MCP adaptation is not executed by this runtime. `platforms` is now enforced by the
  host at load time (port policy; upstream's manifest parser only recognizes the field and gates
  catalogs on it).
- **OS isolation/sandboxing**: the worker receives a filtered env and can run under a configured
  launcher prefix, but this crate does not create a container/seccomp/namespace sandbox, and
  process-group termination is not forced (child kill + kill_on_drop only).
- **Timeouts**: `plugins.load_timeout_seconds <= 0` and `plugins.hook_callback_timeout <= 0`
  (upstream disable/thread-bypass semantics) fall back to bounded defaults instead of becoming
  unbounded.
- **CLI presentation**: existing `hermes plugins` list/show/enable/disable/config/capabilities/
  validate/idle-tasks behavior is preserved; host status reporting and `Runs in:` lines are not
  added to `plugins show`.
- **Tool result normalization**: model-facing results are bounded to 2M chars and errors are
  sanitized; upstream's argument validation/unknown-arg flags and per-tool `deadline_floor` /
  `max_result_size_chars` metadata are not bridged.
