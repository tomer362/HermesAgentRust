//! Command execution behind an execution-backend trait.
//!
//! Mirrors the split of upstream `terminal_backends/`: [`backend`] is `backends.py` plus the
//! `environment.py` contract (spawn, run with a timeout, background start and signal, stdin,
//! env passthrough, cwd mapping, teardown), [`local`] is `local.py`, [`registry`] is
//! `process_registry*.py`, and [`capture`] holds output capture shared by every backend.
//! The `local` and `docker` backends are implemented; the other upstream names resolve to an
//! explicit "not ported" error rather than falling back to local.

pub mod backend;
pub mod capture;
pub mod code;
pub mod docker;
pub mod local;
#[cfg(unix)]
pub mod pty;
pub mod registry;
pub mod remote;
pub mod requirements;
pub mod shell_state;

pub use backend::{
    BACKEND_NAMES, BackendRegistry, CommandSpec, ExecBackend, ExecError, PtyControl, RawOutcome,
    Signal, Spawned, build_configured_backend, check_requirements, check_requirements_configured,
    check_requirements_with, resolve, resolve_docker, sandbox_backend,
};
pub use capture::{Collector, SPILL_CAP_CHARS, SPILL_MAX_AGE_SECONDS, prune_spills, strip_ansi};
pub use code::{
    CellOutcome, CellStatus, ChildEnvPolicy, CodeExecutionBackend, CodeRequest,
    HOST_INTERPRETER_KILL_REJECTION, KernelMetadata, LocalPythonBackend, LogEntry,
    MAX_STDERR_BYTES, MAX_STDOUT_BYTES, PARENT_WATCHDOG_ENV, ProcessTree, RUNNER_CELL_SOURCE,
    RemoteCodeBackend, RpcTransport, SANDBOX_ALLOWED_TOOLS, SystemProcessTree, ToolBridge,
    ToolError, TreeSignal, contains_gateway_lifecycle_command,
    contains_gateway_lifecycle_command_for, contains_host_interpreter_kill, filter_env_passthrough,
    generate_hermes_tools_module, generate_hermes_tools_module_with_transport, is_inert_python,
    is_provider_credential, is_secret_env_name, kernel_runner_source, lifecycle_guard_rejection,
    lifecycle_guard_rejection_for, parent_watchdog_env, poll_file_rpc_once, private_dirs_command,
    remote_kernel_runner_source, scrub_child_env, scrub_child_env_with_policy, shared_system_tree,
    stale_module_names, windows_taskkill_args,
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
pub use remote::daytona::{DaytonaConfig, DaytonaConfig as DaytonaBackendConfig};
pub use remote::modal::ModalConfig;
pub use remote::snapshots::SnapshotStore;
pub use remote::ssh::{SshBackend, SshConfig, coerce_ssh_remote_cwd, ssh_command_args};
pub use remote::vercel::{VercelConfig, create_kwargs as vercel_create_kwargs};
pub use remote::{RemoteOutput, RemoteRequest, SandboxBackend, SandboxRunner, UnavailableRunner};
pub use requirements::{
    HostProbe, ModalBackendState, RequirementProbe, coerce_modal_mode, resolve_modal_backend_state,
};
pub use shell_state::{ParsedOutput, ShellState, shell_quote};
