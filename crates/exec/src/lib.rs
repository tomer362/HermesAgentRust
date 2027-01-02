//! Command execution behind an execution-backend trait.
//!
//! Mirrors the split of upstream `terminal_backends/`: [`backend`] is `backends.py` plus the
//! `environment.py` contract (spawn, run with a timeout, background start and signal, stdin,
//! env passthrough, cwd mapping, teardown), [`local`] is `local.py`, [`registry`] is
//! `process_registry*.py`, [`remote`] holds the SSH and injectable cloud sandbox backends, and
//! [`capture`] / [`shell_state`] hold shared output capture and persistent shell state.

pub mod backend;
pub mod capture;
pub mod code;
pub mod docker;
pub mod local;
#[cfg(unix)]
pub mod pty;
pub mod registry;
pub mod registry_output;
pub mod remote;
pub mod requirements;
pub mod session_cwd;
pub mod shell_secrets;
pub mod shell_state;
pub mod sudo_askpass;
pub mod sudo_prompt;

pub use backend::{
    BACKEND_NAMES, BackendRegistry, CommandSpec, ExecBackend, ExecError, PtyControl, RawOutcome,
    Signal, Spawned, build_configured_backend, check_requirement_report_configured,
    check_requirement_report_with, check_requirements, check_requirements_configured,
    check_requirements_with, resolve, resolve_docker, sandbox_backend,
};
pub use capture::{Collector, SPILL_CAP_CHARS, SPILL_MAX_AGE_SECONDS, prune_spills, strip_ansi};
pub use code::{
    CellOutcome, CellStatus, ChildEnvPolicy, CodeExecutionBackend, CodeRequest,
    EXTERNAL_GATEWAY_SUPERVISOR_ENV, GATEWAY_ENV_MARKER, GatewayPidOwnership, GatewaySupervisor,
    HOST_INTERPRETER_KILL_REJECTION, KernelMetadata, LAUNCHD_LABEL_ENV, LAUNCHD_XPC_ENV,
    LifecycleScanLimits, LocalPythonBackend, LogEntry, MAX_STDERR_BYTES, MAX_STDOUT_BYTES,
    PARENT_WATCHDOG_ENV, PreparedPythonPath, ProcessTree, PythonPathConfig, PythonPathSettings,
    RUNNER_CELL_SOURCE, RemoteCodeBackend, RpcTransport, S6_SUPERVISED_ENV, SANDBOX_ALLOWED_TOOLS,
    SUPERVISED_CHILD_ENV, SYSTEMD_INVOCATION_ENV, ScriptRead, SystemProcessTree, ToolBridge,
    ToolError, TreeSignal, contains_gateway_lifecycle_command,
    contains_gateway_lifecycle_command_for,
    contains_gateway_lifecycle_command_or_referenced_script, contains_host_interpreter_kill,
    contains_launchctl_submit_command, current_profile_name_with, default_hermes_home,
    detect_gateway_supervisor, filter_env_passthrough, gateway_supervised_with,
    generate_hermes_tools_module, generate_hermes_tools_module_with_transport,
    is_gateway_supervisor_process, is_inert_python, is_provider_credential, is_secret_env_name,
    is_supervised_gateway_launch, kernel_runner_source, launchd_job_label, launchd_service_label,
    lifecycle_guard_rejection, lifecycle_guard_rejection_for, parent_watchdog_env,
    poll_file_rpc_once, prepare_child_pythonpath, private_dirs_command, read_script_from_fs,
    remote_kernel_runner_source, scan_gateway_lifecycle_with_reader, scrub_child_env,
    scrub_child_env_with_policy, shared_system_tree, stale_module_names, windows_taskkill_args,
};
pub use docker::{
    DEFAULT_IMAGE, DEFAULT_SHM_SIZE, DockerBackend, DockerConfig, docker_runtime_name,
    docker_runtime_start_hint, find_docker, reap_orphan_containers, reuse_environment_fingerprint,
    sanitize_label_value, sanitize_task_id_for_path, translate_mounted_host_path,
};
pub use local::LocalBackend;
#[cfg(unix)]
pub use pty::PtyQueryResponder;
pub use registry::{
    Clock, MAX_HANDOFFS_PER_CHILD, MAX_OUTPUT_CHARS, MAX_PROCESSES, MAX_RETAINED_RESULTS,
    PROMOTE_AFTER_WAIT_POLL, Process, ProcessProbe, RESULT_RETENTION_SECONDS, Redactor, Registry,
    SpawnOptions, SystemClock, WaitPolicy, WatcherRoute,
};
pub use remote::daytona::{
    DaytonaConfig, DaytonaConfig as DaytonaBackendConfig, disk_limit_mb, resolve_remote_home_cwd,
    sandbox_name as daytona_sandbox_name, shaped_resources as daytona_shaped_resources,
};
pub use remote::modal::ModalConfig;
pub use remote::profile_sync::{
    ProfileSyncPlan, profile_sync_plan, profile_sync_plan as enumerate_profile_sync_files,
};
pub use remote::snapshots::SnapshotStore;
pub use remote::ssh::{
    ControlSocketDir, SshBackend, SshConfig, coerce_ssh_remote_cwd, control_socket_path,
    open_control_dir, resolve_control_dir_with, ssh_close_master_args, ssh_command_args,
};
pub use remote::ssh_sync::{
    FileSyncManager, SyncTransport, cleanup_stale_sync_back_temp, fallback_remote_home,
    parse_remote_home, quoted_mkdir_command, quoted_rm_command, relative_under_base,
    unique_parent_dirs,
};
pub use remote::vercel::{
    ErrorFacts, VercelConfig, create_kwargs as vercel_create_kwargs, is_transient_error,
    retry_transient as vercel_retry_transient,
};
pub use remote::{
    RemoteOutput, RemoteRequest, SandboxBackend, SandboxPrepare, SandboxRunner, UnavailableRunner,
};
pub use requirements::{
    HostProbe, ModalBackendState, RequirementProbe, RequirementReport, coerce_modal_mode,
    resolve_modal_backend_state,
};
pub use session_cwd::{SESSION_CWD_MAX_AGE_SECONDS, SessionCwdStore};
pub use shell_secrets::{SecretHandoff, secret_shaped_name};
pub use shell_state::{
    ParsedOutput, ShellState, append_dropped_path_entries, prepend_shell_init,
    resolve_shell_init_files, resolve_terminal_temp_dir, shell_quote,
};
pub use sudo_askpass::{
    CAPABILITY_PROBE, SUDO_ASKPASS_PREFIX, SUDO_ASKPASS_SUFFIX, SUDO_ASKPASS_TIMEOUT_TOKEN,
    build_prologue, count_real_sudo_invocations, fill_timeout_token, has_background_sudo,
    has_own_stdin_or_askpass, rewrite_real_sudo_invocations, sudo_command_words,
    transform_sudo_command,
};
pub use sudo_prompt::{
    SUDO_HEADLESS_FAILURES, SUDO_PROMPT_TIMEOUT_SECONDS, SudoPasswordCache, SudoPrompt,
    SudoPromptOutcome, append_sudo_headless_tip, headless_sudo_failure,
    invalidate_cached_sudo_on_auth_failure, redaction_scope_for_profile,
    register_sudo_password_for_redaction, resolve_sudo_password, wrong_password_failure,
};
