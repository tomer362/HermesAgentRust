# Plugin host and external Python worker: scope, parity notes and gaps

This module is a bounded Rust port of the plugin host/runtime parts of the pinned upstream
(`hermes_cli/plugins.py`, `plugins_discovery.py`, `plugins_manifest.py`, `plugins_loader.py`,
`plugins_dispatch.py`, `plugins_context.py`, `plugin_host.py`, `plugin_host_wire.py`,
`plugin_host_child.py`, `plugin_capabilities.py`, and `plugin_events.py`).

## Ported in this slice

- **Discovery and manifests**: root `plugin.yaml` / `plugin.yml` / portable `plugin.json`
  discovery under `<profile>/plugins`, one category level (`web/exa`), the same root-category
  skips and identity aliases as the existing `hermes plugins list` CLI discovery. Unknown fields
  warn and are tolerated; newer `manifest_version` warns; static `validate_plugin_dir` covers the
  CLI validation checks plus `manifest_version`, `python_runtime` and runtime license.
- **Selection and ordering**: `plugins.enabled` / `plugins.disabled` (disabled wins), manifest
  name/key/leaf aliases, advisory `requires_plugins` dependency order with missing-dependency
  warnings and cycle fallback to alphabetical order.
- **Explicit enablement**: only `plugins.isolation: host` starts a worker. `in_process` (the
  default) and profiles with no enabled plugins never spawn a process; `PluginHost` reports empty
  tools/hooks and preserves the empty-plugin behavior. `plugins.host.launcher` is applied as an
  argv prefix.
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
- **PluginContext bridge**: `register_tool`, `register_hook`, `on_unload`, `has_plugin`,
  `plugin_id`, `manifest` in the embedded Python worker. Tools/hooks are collected by `load` and
  callbacks stay in the worker; the host calls them by plugin/tool/hook name. Callback payload
  filtering matches upstream signature adaptation (declared kwargs only, `**kwargs` gets all);
  async callbacks/handlers are awaited with `asyncio.run`.
- **Tool registration policy and dispatcher bridge**: provider-safe names, built-in name/alias
  reservation with `override=True` + `tools.override` capability grant (or legacy
  `allow_tool_override: true`), optional per-plugin allowlist, duplicate/cross-plugin collision
  skipping, effect (`read_only` / `workspace_write` / `external`) and `requires_approval`
  metadata, `trust: untrusted` forcing approval for non-read-only tools. `PluginTool` attaches to
  `Tools` through `with_plugin_tools`, appears in definitions, participates in `prepare`,
  `approve_external` (fail-closed when approval-required) and `invoke`, and can replace a
  built-in slot only when the override was granted.
- **Lifecycle hook dispatch**: `invoke_hook` / `invoke_hook_with_cancel` iterate plugins that
  registered a hook in load order, isolate callback failures per plugin, treat `post_tool_call`
  and other observer hooks fail-open, and fail closed (`{"action":"block",...}`) for
  `pre_tool_call` on callback error, timeout or cancellation.

## Port-specific policy extensions

- `plugins.entries.<key>.allowed_tools` (list): when present, only listed plugin tools register;
  an empty or malformed list is default-deny. Upstream has no equivalent per-plugin tool
  allowlist (only `mcp_allowlist` for plugin-to-MCP calls).
- `plugins.entries.<key>.trust: untrusted`: marks non-read-only plugin tools approval-required.
  Upstream plugins are full-trust unless the user/operator grants capabilities; this is a
  conservative port policy for the bounded host.
- Tool metadata `effect`, `read_only`, `requires_approval`, `override` are accepted as additive
  keyword arguments by the worker's `register_tool` wrapper; upstream's existing `register_tool`
  arguments are accepted/ignored where they do not apply out of process.

## Gaps (not ported / intentionally bounded)

- **In-process Python plugins**: no Python embedding in the Rust process. `plugins.isolation:
  in_process` does not execute Python plugins; only `host` does. Bundled Python plugins and
  their Rust equivalents are not loaded through this runtime.
- **Entry-point plugins** (`importlib.metadata` group `hermes_agent.plugins`) and project
  plugins (`HERMES_ENABLE_PROJECT_PLUGINS`); only user directory plugins under
  `<profile>/plugins` are discovered.
- **Full bidirectional host protocol**: nested `ctx.dispatch_tool`, host-owned LLM/state/event
  facades, provider object proxies, class/ABC adaptation and `spawn_task` are not implemented.
  The worker rejects their `ctx` attributes with a clear error (plugin load fails closed).
- **Other PluginContext registration surfaces**: skills, slash commands, CLI commands,
  middleware, system prompt sections, session env resolvers, redaction patterns, locales,
  event bus `emit`/`subscribe`, auxiliary tasks, provider registrars (image/video/web/browser/
  TTS/STT/memory/context engine/delegation/secret source/terminal env), dashboard APIs,
  `call_mcp`, message injection, cards and approval transports.
- **Hook integration into the native turn loop**: the host can dispatch any lifecycle hook and
  the host/worker adapters are tested, but the CLI/API turn executor does not yet call
  `pre_tool_call`/`post_tool_call`/LLM/session hooks. Only plugin tools are attached in the CLI
  chat path.
- **Python dependency installation/admission and package manager** (`pm/*`), install/update/
  remove/catalog/doctor/validate-probe/pack commands, provenance pins, capability consent UI
  and managed-scope pinning (`plugins.isolation`/`host.launcher` managed overlay).
- **Manifest gates not enforced at runtime**: `requires_hermes` syntax is validated but not
  version-gated (the port's version axis differs); `python_dependencies` are surfaced only and
  never installed; `kind` special discovery (`model-provider`, `exclusive`, `platform`) is not
  routed to dedicated loaders; portable `plugin.json` packages are discovered/listed but their
  skills/MCP adaptation is not executed by this runtime.
- **OS isolation/sandboxing**: the worker receives a filtered env and can run under a configured
  launcher prefix, but this crate does not create a container/seccomp/namespace sandbox, and
  process-group termination is not forced (child kill + kill_on_drop only).
- **Timeouts**: `plugins.load_timeout_seconds <= 0` and `plugins.hook_callback_timeout <= 0`
  (upstream disable/thread-bypass semantics) fall back to bounded defaults instead of becoming
  unbounded.
- **CLI presentation**: existing `hermes plugins` list/show/enable/disable/config/capabilities/
  validate/idle-tasks behavior is preserved unchanged; this module does not add `plugins doctor`,
  install/update/search/browse, host status reporting or `Runs in:` lines to `plugins show`.
- **Tool result normalization**: model-facing results are bounded to 2M chars and errors are
  sanitized; upstream's argument validation/unknown-arg flags and per-tool `deadline_floor` /
  `max_result_size_chars` metadata are not bridged.
