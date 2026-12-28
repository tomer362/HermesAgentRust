//! Bounded plugin host runtime and external Python worker bridge.
//!
//! Upstream's plugin system (`hermes_cli/plugins.py`, `plugins_loader.py`, `plugin_host.py`,
//! `plugin_host_child.py`) imports `plugin.yaml` directory plugins and runs `register(ctx)` to
//! register tools, hooks and provider objects. This port keeps the observable surface that fits
//! the native Rust runtime:
//!
//! * manifest discovery/loading/validation mirroring the existing `hermes plugins` CLI scan, plus
//!   opt-in project plugins (`HERMES_ENABLE_PROJECT_PLUGINS`) and Python entry-point metadata
//!   discovery (`hermes_agent.plugins` from `*.dist-info`/`*.egg-info` without importing code);
//! * enable/disable gating from `plugins.enabled` / `plugins.disabled`;
//! * advisory `requires_plugins` load ordering with cycle fallback;
//! * a lazy, explicitly enabled (`plugins.isolation: host`) external Python worker subprocess
//!   with a bounded newline-JSON protocol (handshake, per-request timeouts, cancellation,
//!   stalled-worker termination and bounded restart);
//! * fail-closed worker env/credential scoping from manifest declarations and profile `.env`;
//! * `ctx.register_tool` / `ctx.register_hook` / `ctx.register_command` /
//!   `ctx.register_middleware` / `ctx.register_skill` / `ctx.register_provider` /
//!   `ctx.register_system_prompt_section` / `ctx.on_unload` bridges, with host-side validation,
//!   tool allowlist/override/effect/approval policy and `Tools` integration;
//! * bidirectional nested host requests for `ctx.dispatch_tool` (loaded hosted plugin tools plus
//!   an optional `HostToolDispatch` native seam, recursion-bounded and allowlist-aware) and the
//!   read-only `ctx.get_config` settings facade;
//! * lifecycle hook dispatch with per-plugin isolation, fail-closed `pre_tool_call`, and a
//!   `hermes_runtime::TurnHooks` implementation wired into the native turn loop (pre/post tool,
//!   pre/post LLM-turn, session start/end and request middleware);
//! * data-only provider profiles integrated with the provider registry, read-only plugin skills
//!   in `skills_list`/`skill_view` and plugin slash commands in interactive chat.
//!
//! Out-of-process provider object proxies/classes, bundled plugin translation, dashboard routes,
//! full LLM/state/delegation facades, event-bus emit/subscribe and the remote Git/catalog package
//! manager remain recorded gaps in `GAPS.md`.
pub mod host;
pub mod isolation;
pub mod manifest;
pub mod worker;

#[cfg(test)]
mod tests;

pub use host::{
    DiagnosticLevel, HostToolDispatch, MAX_PLUGIN_TOOL_RESULT_CHARS, MiddlewareOutcome,
    PluginCommandRegistration, PluginDiagnostic, PluginHost, PluginProviderRegistration,
    PluginRuntimeOptions, PluginSkillRegistration, PluginSystemPromptSection, PluginTool,
    PluginToolRegistration, attach_profile_plugins, is_builtin_tool_name,
};
pub use isolation::{IsolationReport, IsolationVerdict, audit_plugin_dir};
pub use manifest::{
    PluginDependency, PluginDiscoveryOptions, PluginManifest, ValidationCheck, ValidationReport,
    dedupe_manifests, discover_entrypoint_manifests, discover_plugins,
    discover_plugins_with_options, enabled_selection, is_enabled, is_skipped_plugin_dir,
    load_order, manifest_file, parse_manifest, validate_plugin_dir,
};
pub use worker::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_RESTART_BUDGET, DEFAULT_RESTART_WINDOW,
    DEFAULT_START_TIMEOUT, DEFAULT_TOOL_TIMEOUT, HostRequestHandler, IsolationMode,
    MAX_WORKER_FRAME_BYTES, PLUGIN_WORKER_PROTOCOL, WorkerClient, WorkerConfig, WorkerError,
    build_worker_env, ping_worker, shutdown_worker,
};
