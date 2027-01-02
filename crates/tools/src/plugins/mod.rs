//! Bounded plugin host runtime and external Python worker bridge.
//!
//! Upstream's plugin system (`hermes_cli/plugins.py`, `plugins_loader.py`, `plugin_host.py`,
//! `plugin_host_child.py`) imports `plugin.yaml` directory plugins and runs `register(ctx)` to
//! register tools, hooks and provider objects. This port keeps the observable surface that fits
//! the native Rust runtime:
//!
//! * manifest discovery/loading/validation mirroring the existing `hermes plugins` CLI scan, plus
//!   opt-in project plugins (`HERMES_ENABLE_PROJECT_PLUGINS`), Python entry-point metadata
//!   discovery (`hermes_agent.plugins` from `*.dist-info`/`*.egg-info` without importing code),
//!   and runtime `platforms` gating against the current OS family;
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
//!   pre/post LLM-turn, session start/end and request middleware), chained with the shell-hook
//!   bridge and shared through `ProfileHookRuntime` across CLI/gateway/RPC/ACP turns and
//!   gateway/RPC lifecycle events;
//! * data-only provider profiles integrated with the provider registry, read-only plugin skills
//!   in `skills_list`/`skill_view` and plugin slash commands in interactive chat.
//!
//! The host also exposes a trust-gated `ctx.llm` facade backed by an injectable
//! `PluginLlmBackend`, atomic `ctx.set_config` writes with plugin-relative key containment, and
//! bridging of media object providers into the native `MediaProviderRegistry`. Out-of-process
//! provider class/ABC adaptation for the remaining native registries, bundled plugin translation,
//! dashboard routes, session RPC/callable references and the remote Git/catalog package manager
//! remain recorded gaps in `GAPS.md`.
pub mod blueprints;
mod config_facade;
pub mod host;
pub mod in_process;
pub mod isolation;
pub mod llm;
pub mod manifest;
pub mod media_bridge;
pub mod pm;
pub mod pm_receipt;
pub mod portable;
mod process;
pub mod runtime;
pub mod shell_hooks;
pub mod worker;

#[cfg(test)]
mod tests;

pub use blueprints::{PluginAutomationBlueprint, PluginBlueprintSlot};
pub use host::{
    DiagnosticLevel, HostToolDispatch, MAX_PLUGIN_TOOL_RESULT_CHARS, MiddlewareOutcome,
    PluginCliCommandRegistration, PluginCommandRegistration, PluginDiagnostic, PluginHost,
    PluginLocaleRegistration, PluginMcpServerRegistration, PluginObjectProviderRegistration,
    PluginProviderRegistration, PluginRuntimeOptions, PluginSessionEnvRegistration,
    PluginSkillRegistration, PluginSystemPromptSection, PluginTool, PluginToolRegistration,
    attach_host_to_tools, attach_profile_plugins, is_builtin_tool_name,
};
pub use in_process::{
    IN_PROCESS_ENV_MARKER, IN_PROCESS_PROTOCOL, InProcessRuntimeStatus, build_in_process_env,
};
pub use isolation::{IsolationReport, IsolationVerdict, audit_plugin_dir};
pub use llm::{PluginLlmBackend, PluginLlmCall, PluginLlmResponse, PluginLlmUsage};
pub use manifest::{
    PluginDependency, PluginDiscoveryOptions, PluginManifest, ValidationCheck, ValidationReport,
    current_platform, dedupe_manifests, discover_entrypoint_manifests, discover_plugins,
    discover_plugins_with_options, enabled_selection, is_enabled, is_skipped_plugin_dir,
    load_order, manifest_file, normalize_platform, parse_manifest, platform_matches,
    running_hermes_version, validate_plugin_dir, version_satisfies, version_spec_valid,
};
pub use pm::{
    PmAction, PmAdmission, PmCommand, PmCommandOutput, PmDoctorFinding, PmDoctorReport, PmError,
    PmGcReport, PmLock, PmLockOwner, PmOptions, PmOutcome, PmOwnerState, PmPlan, PmPlanStep,
    PmRunner, PmState, ProcessPmRunner, PythonDeclaration, RequirementPolicy, admit_plugin,
    admit_plugin_dir, admit_requirements, build_pm_env, doctor_pm, gc_pm, install_node_sidecar,
    install_plugin_dependencies, install_requirements, list_pm_owners, node_sidecar_present,
    normalized_requirement_name, plan_node_sidecar, plan_plugin_install, plan_plugin_verify,
    plan_requirements, pm_cache_dir, pm_environment_dir, pm_lock_path, pm_root, pm_state_path,
    pm_venv_python, read_pm_lock, read_python_declaration, remove_requirements,
    requirement_set_hash, update_plugin_dependencies, update_requirements,
    validate_requirement_spec, verify_plugin_dependencies, verify_requirements_only,
};
pub use pm_receipt::{
    PM_RECEIPT_KEEP, PmReceipt, PmReceiptStep, PmReceiptWarning, latest_pm_receipt,
    pm_receipts_dir, write_pm_receipt,
};
pub use portable::{
    MCP_SCHEMA_V1, PLUGIN_SCHEMA_V1, PortableMcpServer, PortablePackage, PortableSkill,
    load_portable_package, portable_data_namespace, portable_slug,
};
pub use process::process_exists;
pub use runtime::ProfileHookRuntime;
pub use shell_hooks::{
    ALLOWLIST_FILENAME, ShellHookHooks, ShellHookRun, ShellHookSpec, find_approval, is_tool_event,
    load_allowlist, parse_shell_hooks, run_once_in,
};
pub use worker::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_RESTART_BUDGET, DEFAULT_RESTART_WINDOW,
    DEFAULT_START_TIMEOUT, DEFAULT_TOOL_TIMEOUT, HostRequestHandler, IsolationMode,
    MAX_WORKER_FRAME_BYTES, PLUGIN_WORKER_PROTOCOL, WorkerClient, WorkerConfig, WorkerError,
    build_worker_env, ping_worker, shutdown_worker,
};
