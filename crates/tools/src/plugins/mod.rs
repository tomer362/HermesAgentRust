//! Bounded plugin host runtime and external Python worker bridge.
//!
//! Upstream's plugin system (`hermes_cli/plugins.py`, `plugins_loader.py`, `plugin_host.py`,
//! `plugin_host_child.py`) imports `plugin.yaml` directory plugins and runs `register(ctx)` to
//! register tools, hooks and provider objects. This port keeps the observable surface that fits
//! the native Rust runtime:
//!
//! * manifest discovery/loading/validation mirroring the existing `hermes plugins` CLI scan;
//! * enable/disable gating from `plugins.enabled` / `plugins.disabled`;
//! * advisory `requires_plugins` load ordering with cycle fallback;
//! * a lazy, explicitly enabled (`plugins.isolation: host`) external Python worker subprocess
//!   with a bounded newline-JSON protocol (handshake, per-request timeouts, cancellation,
//!   stalled-worker termination and bounded restart);
//! * fail-closed worker env/credential scoping from manifest declarations and profile `.env`;
//! * `ctx.register_tool` / `ctx.register_hook` / `ctx.on_unload` bridge, with host-side tool
//!   allowlist, built-in override capability gate, effect and approval metadata, and bridging
//!   into [`crate::dispatcher::Tools`] through [`crate::dispatcher::Tool::Plugin`];
//! * lifecycle hook dispatch with per-plugin isolation and fail-closed `pre_tool_call`.
//!
//! Out-of-process provider objects/proxies, entry-point plugins, bundled plugin translation,
//! skills/slash-commands/commands/middleware/system prompt sections/provider registrars,
//! dashboard routes and Python-side `ctx.dispatch_tool` re-entry remain recorded gaps in
//! `GAPS.md`.

pub mod host;
pub mod manifest;
pub mod worker;

#[cfg(test)]
mod tests;

pub use host::{
    DiagnosticLevel, MAX_PLUGIN_TOOL_RESULT_CHARS, PluginDiagnostic, PluginHost,
    PluginRuntimeOptions, PluginTool, PluginToolRegistration, is_builtin_tool_name,
};
pub use manifest::{
    PluginDependency, PluginManifest, ValidationCheck, ValidationReport, dedupe_manifests,
    discover_plugins, enabled_selection, is_enabled, load_order, manifest_file, parse_manifest,
    validate_plugin_dir,
};
pub use worker::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_RESTART_BUDGET, DEFAULT_RESTART_WINDOW,
    DEFAULT_START_TIMEOUT, DEFAULT_TOOL_TIMEOUT, IsolationMode, MAX_WORKER_FRAME_BYTES,
    PLUGIN_WORKER_PROTOCOL, WorkerClient, WorkerConfig, WorkerError, build_worker_env, ping_worker,
    shutdown_worker,
};
