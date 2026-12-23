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

pub use backend::{
    BACKEND_NAMES, BackendRegistry, CommandSpec, ExecBackend, ExecError, PtyControl, RawOutcome,
    Signal, Spawned, check_requirements, resolve, resolve_docker,
};
pub use capture::strip_ansi;
pub use code::{
    CellOutcome, CellStatus, CodeExecutionBackend, CodeRequest, KernelMetadata, LocalPythonBackend,
    MAX_STDERR_BYTES, MAX_STDOUT_BYTES, SANDBOX_ALLOWED_TOOLS, ToolBridge, ToolError,
    generate_hermes_tools_module, is_secret_env_name, scrub_child_env,
};
pub use docker::{
    DEFAULT_IMAGE, DEFAULT_SHM_SIZE, DockerBackend, DockerConfig, docker_runtime_name,
    docker_runtime_start_hint, find_docker, reap_orphan_containers, reuse_environment_fingerprint,
    sanitize_label_value, sanitize_task_id_for_path, translate_mounted_host_path,
};
pub use local::LocalBackend;
#[cfg(unix)]
pub use pty::PtyQueryResponder;
pub use registry::{MAX_OUTPUT_CHARS, MAX_PROCESSES, Process, Redactor, Registry, SpawnOptions};
