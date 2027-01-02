//! The execution-backend contract and the backend registry (upstream `backends.py`,
//! `environment.py`, `lifecycle.py`).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::io::AsyncRead;

use hermes_config::terminal::TerminalConfig;

use crate::docker::{DockerBackend, DockerConfig};
use crate::local::LocalBackend;
use crate::remote::daytona::{self, DaytonaConfig};
use crate::remote::modal::{self, ModalConfig};
use crate::remote::ssh::{SshBackend, SshConfig, coerce_ssh_remote_cwd};
use crate::remote::vercel::{self, VercelConfig};
use crate::remote::{SandboxRunner, SnapshotStyle, UnavailableRunner, snapshots::SnapshotStore};
use crate::requirements::{self, HostProbe, RequirementReport};

/// Backends upstream's `_ENV_BUILDERS` knows, in its order.
pub const BACKEND_NAMES: [&str; 6] = [
    "local",
    "docker",
    "modal",
    "daytona",
    "vercel_sandbox",
    "ssh",
];

/// What to run. `env` is added to the child's environment only; the process's own is never
/// touched. `timeout` (seconds) applies to foreground runs.
#[derive(Clone, Debug, Default)]
pub struct CommandSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// Environment variable names removed from the child process env (upstream `None` resolver
    /// values: unset inherited names).
    pub env_remove: Vec<String>,
    pub timeout: u64,
    /// Ask the local backend for a pseudo-terminal (background PTY sessions).
    pub pty: bool,
    /// Run through a login shell (`bash -l -c`) for snapshot bootstrap commands.
    pub login: bool,
    /// Optional path to tee the full raw stream into when foreground capture overflows.
    pub spill_path: Option<PathBuf>,
    /// Optional stdin payload (the persistent-shell secret handoff carries declarations here so
    /// secrets never enter command arguments, environment or disk snapshots).
    pub stdin_data: Option<String>,
    /// Optional host output-log path for background pipe spawns (stdout+stderr redirected there).
    pub output_log: Option<PathBuf>,
}

#[derive(Debug)]
pub struct RawOutcome {
    pub output: String,
    pub exit_code: i64,
    /// Characters the bounded capture dropped between head and tail.
    pub dropped_chars: usize,
    /// Spill file created on overflow (raw; the tool layer redacts and attaches metadata).
    pub full_output_path: Option<PathBuf>,
    /// Total characters the stream produced before bounded capture.
    pub output_total_chars: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

/// The writable master side of a PTY background process: raw stdin bytes, EOF and resize.
pub trait PtyControl: Send + Sync {
    fn write(&self, data: &[u8]) -> io::Result<()>;
    fn send_eof(&self) -> io::Result<()>;
    fn resize(&self, rows: u16, cols: u16) -> io::Result<()>;
}

/// A started background process: its streams and a future resolving to the exit code once the
/// shell is gone. Dropping the future must not leave the process running.
pub struct Spawned {
    pub pid: u32,
    pub stdout: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    /// Present for a real PTY session; pipe-mode sessions have no live stdin.
    pub control: Option<Arc<dyn PtyControl>>,
    /// True when this process was actually allocated a PTY.
    pub pty: bool,
    /// Why a requested PTY fell back to pipe mode.
    pub pty_fallback: Option<String>,
    pub exit: Pin<Box<dyn Future<Output = io::Result<i64>> + Send>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// A name upstream does not know (`Unknown environment type`).
    Unknown(String),
    /// A real upstream backend this port has not implemented.
    NotPorted(String),
    /// The backend's runtime requirement is unavailable (missing CLI, daemon down).
    Unavailable { reason: String, hint: String },
    /// Invalid backend configuration that would fail at start (e.g. contradictory network flags).
    Invalid(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(name) => {
                let known: Vec<String> = BACKEND_NAMES.iter().map(|n| format!("'{n}'")).collect();
                write!(
                    f,
                    "Unknown environment type: {name}. Use {}",
                    known.join(", ")
                )
            }
            Self::NotPorted(name) => write!(
                f,
                "Terminal backend '{name}' is not ported yet; only 'local' and 'docker' are implemented in this port. Set terminal.backend to 'local' or 'docker'."
            ),
            Self::Unavailable { reason, hint } => write!(f, "{reason} {hint}"),
            Self::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ExecError {}

/// An execution environment: where commands run. Methods mirror upstream's
/// `BaseEnvironment`; remote backends (docker, ssh, modal, daytona, vercel_sandbox,
/// managed modal) implement the same surface.
#[async_trait]
pub trait ExecBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Run to completion within `spec.timeout`, killing the command on expiry (exit 124).
    async fn run(&self, spec: &CommandSpec) -> io::Result<RawOutcome>;

    /// Start a background process without waiting for it.
    fn spawn(&self, spec: &CommandSpec) -> io::Result<Spawned>;

    /// Signal a background process (and its group or sandbox process tree).
    fn signal(&self, pid: u32, signal: Signal);

    /// Send bytes to a background process's stdin. Backends without a stdin channel say so.
    async fn write_stdin(&self, _pid: u32, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend has no stdin channel",
        ))
    }

    /// Resize a background process's PTY. Backends without a PTY say so.
    fn resize(&self, _pid: u32, _rows: u16, _cols: u16) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend has no PTY to resize",
        ))
    }

    /// Map a host workspace path to the path commands see (identity when they share a
    /// filesystem; a container or sandbox mount otherwise).
    fn map_cwd(&self, host: &Path) -> PathBuf {
        host.to_path_buf()
    }

    /// Initial cwd for a session that has not observed a `cd` yet; `None` uses
    /// [`Self::map_cwd`] on the host workspace. Remote backends return their configured remote
    /// directory here so the host workspace path is never sent as the first `cd` target.
    fn initial_cwd(&self) -> Option<PathBuf> {
        None
    }

    /// Tear the environment down (`lifecycle.py` cleanup).
    async fn cleanup(&self) {}
}

/// Backends by name. Names upstream knows but this port lacks fail as [`ExecError::NotPorted`].
pub struct BackendRegistry {
    backends: HashMap<&'static str, Arc<dyn ExecBackend>>,
}

impl BackendRegistry {
    pub fn builtin() -> Self {
        let mut registry = Self {
            backends: HashMap::new(),
        };
        registry.register(Arc::new(LocalBackend));
        registry.register(Arc::new(DockerBackend::new(DockerConfig::default())));
        registry.register(Arc::new(SshBackend::new(SshConfig::default())));
        registry.register(Arc::new(modal::backend(
            ModalConfig::default(),
            Arc::new(UnavailableRunner::new(
                "modal is required for direct modal terminal backend. Run hermes setup terminal and select Modal.",
                "",
            )),
        )));
        registry.register(Arc::new(daytona::backend(
            DaytonaConfig::default(),
            Arc::new(UnavailableRunner::new(
                "the 'daytona' backend is missing its API key or SDK",
                "",
            )),
        )));
        registry.register(Arc::new(vercel::backend(
            VercelConfig::default(),
            Arc::new(UnavailableRunner::new(
                "vercel is required for the Vercel Sandbox terminal backend. Run hermes setup terminal and select Vercel Sandbox.",
                "",
            )),
        )));
        registry
    }

    pub fn register(&mut self, backend: Arc<dyn ExecBackend>) {
        self.backends.insert(backend.name(), backend);
    }

    /// The backend for `name`; an empty name is upstream's default, `local`. A name that is
    /// not registered fails explicitly, never falling back to local.
    pub fn get(&self, name: &str) -> Result<Arc<dyn ExecBackend>, ExecError> {
        let name = name.trim();
        let name = if name.is_empty() { "local" } else { name };
        if let Some(backend) = self.backends.get(name) {
            return Ok(Arc::clone(backend));
        }
        if BACKEND_NAMES.contains(&name) {
            Err(ExecError::NotPorted(name.to_owned()))
        } else {
            Err(ExecError::Unknown(name.to_owned()))
        }
    }
}

/// Resolve `terminal.backend` against the built-in registry.
pub fn resolve(name: &str) -> Result<Arc<dyn ExecBackend>, ExecError> {
    static BUILTIN: OnceLock<BackendRegistry> = OnceLock::new();
    BUILTIN.get_or_init(BackendRegistry::builtin).get(name)
}

/// Resolve a backend with Docker configuration (the terminal tool's path). Other backends ignore
/// the Docker config and resolve through the built-in registry.
pub fn resolve_docker(config: DockerConfig) -> Result<Arc<dyn ExecBackend>, ExecError> {
    Ok(Arc::new(DockerBackend::new(config)))
}

/// Check upstream's terminal-backend requirements for `name` against the default config and
/// host environment.
pub fn check_requirements(name: &str) -> Result<(), ExecError> {
    check_requirements_configured(name, &TerminalConfig::default())
}

/// Check requirements for `name` with the profile's terminal config and an injectable probe.
pub fn check_requirements_with(
    name: &str,
    config: &TerminalConfig,
    probe: &dyn requirements::RequirementProbe,
) -> Result<(), ExecError> {
    requirements::check_requirements_with(name, config, probe)
}

pub fn check_requirements_configured(name: &str, config: &TerminalConfig) -> Result<(), ExecError> {
    check_requirements_with(name, config, &HostProbe)
}

/// Requirement status plus selection details for doctor / `hermes tools terminal`.
pub fn check_requirement_report_with(
    name: &str,
    config: &TerminalConfig,
    probe: &dyn requirements::RequirementProbe,
) -> RequirementReport {
    requirements::check_requirement_report_with(name, config, probe)
}

pub fn check_requirement_report_configured(
    name: &str,
    config: &TerminalConfig,
) -> RequirementReport {
    check_requirement_report_with(name, config, &HostProbe)
}

/// Build the backend selected by `terminal.backend` from a parsed config. Cloud backends accept an
/// injected [`SandboxRunner`] (real SDK adapter or test fake); without one their requirement
/// check fails with an actionable error instead of silently falling back to local.
pub fn build_configured_backend(
    name: &str,
    config: &TerminalConfig,
    profile: &Path,
    task_id: &str,
    runner: Option<Arc<dyn SandboxRunner>>,
) -> Result<Arc<dyn ExecBackend>, ExecError> {
    let name = name.trim();
    let name = if name.is_empty() { "local" } else { name };
    match name {
        "local" => Ok(Arc::new(LocalBackend)),
        "docker" => Ok(Arc::new(DockerBackend::new(DockerConfig::default()))),
        "ssh" => {
            check_requirements_with(name, config, &HostProbe)?;
            let subprocess_home = std::env::var_os("HERMES_HOME")
                .map(PathBuf::from)
                .map(|home| home.join("home"));
            let real_home = std::env::var_os("HOME").map(PathBuf::from);
            let configured_cwd = match config.cwd.trim() {
                "" | "." | "auto" | "cwd" => "~".to_owned(),
                text => text.to_owned(),
            };
            let cwd = coerce_ssh_remote_cwd(
                &configured_cwd,
                "ssh",
                subprocess_home.as_deref(),
                real_home.as_deref(),
            );
            let ssh = SshConfig {
                host: config.ssh_host.clone(),
                user: config.ssh_user.clone(),
                port: config.ssh_port,
                key_path: config.ssh_key.clone(),
                identity_agent: config.ssh_agent.clone(),
                extra_options: config.ssh_options.clone(),
                cwd,
                persistent: config.ssh_persistent,
                sync_back_max_bytes: config.sync_back_max_bytes,
                ..SshConfig::default()
            };
            Ok(Arc::new(SshBackend::new(ssh).with_profile_sync(
                profile.to_path_buf(),
                config.credential_files.clone(),
                config.sync_back_max_bytes,
            )))
        }
        "modal" => {
            let runner = match runner {
                Some(runner) => runner,
                None => {
                    check_requirements_with(name, config, &HostProbe)?;
                    return Err(ExecError::Unavailable {
                        reason: "modal is required for direct modal terminal backend. Run hermes setup terminal and select Modal.".into(),
                        hint: String::new(),
                    });
                }
            };
            let backend_config = ModalConfig {
                image: config.modal_image.clone(),
                modal_mode: config.modal_mode.clone(),
                cpu: config.container_cpu,
                memory_mb: config.container_memory,
                disk_mb: config.container_disk,
                persistent_filesystem: config.container_persistent,
                task_id: task_id.to_owned(),
                snapshot_store: Some(profile.join("modal_snapshots.json")),
                ..ModalConfig::default()
            };
            Ok(Arc::new(
                modal::backend(backend_config, runner).with_profile_sync(
                    profile.to_path_buf(),
                    config.credential_files.clone(),
                    "/root",
                    config.sync_back_max_bytes,
                ),
            ))
        }
        "daytona" => {
            let runner = match runner {
                Some(runner) => runner,
                None => {
                    check_requirements_with(name, config, &HostProbe)?;
                    return Err(ExecError::Unavailable {
                        reason: "the 'daytona' backend is missing its API key or SDK".into(),
                        hint: String::new(),
                    });
                }
            };
            let backend_config = DaytonaConfig {
                image: config.daytona_image.clone(),
                cpu: config.container_cpu,
                memory_mb: config.container_memory,
                disk_mb: config.container_disk,
                persistent_filesystem: config.container_persistent,
                task_id: task_id.to_owned(),
                ..DaytonaConfig::default()
            };
            Ok(Arc::new(
                daytona::backend(backend_config, runner).with_profile_sync(
                    profile.to_path_buf(),
                    config.credential_files.clone(),
                    daytona::DEFAULT_REMOTE_HOME,
                    config.sync_back_max_bytes,
                ),
            ))
        }
        "vercel_sandbox" => {
            let runner = match runner {
                Some(runner) => runner,
                None => {
                    check_requirements_with(name, config, &HostProbe)?;
                    return Err(ExecError::Unavailable {
                        reason: "vercel is required for the Vercel Sandbox terminal backend. Run hermes setup terminal and select Vercel Sandbox.".into(),
                        hint: String::new(),
                    });
                }
            };
            let backend_config = VercelConfig {
                runtime: config.vercel_runtime.clone(),
                image: config.vercel_image.clone(),
                cpu: config.container_cpu,
                memory_mb: config.container_memory,
                disk_mb: config.container_disk,
                persistent_filesystem: config.container_persistent,
                task_id: task_id.to_owned(),
                snapshot_store: Some(profile.join("vercel_sandbox_snapshots.json")),
                ..VercelConfig::default()
            };
            Ok(Arc::new(
                vercel::backend(backend_config, runner).with_profile_sync(
                    profile.to_path_buf(),
                    config.credential_files.clone(),
                    vercel::DEFAULT_CWD,
                    config.sync_back_max_bytes,
                ),
            ))
        }
        other if BACKEND_NAMES.contains(&other) => Err(ExecError::NotPorted(other.to_owned())),
        other => Err(ExecError::Unknown(other.to_owned())),
    }
}

/// Build a [`SandboxBackend`](crate::remote::SandboxBackend) with an injected runner directly;
/// exposed for hosts/tests that construct cloud backends without `TerminalConfig`.
pub fn sandbox_backend(
    name: &'static str,
    cwd: &str,
    task_id: &str,
    persistent: bool,
    runner: Arc<dyn SandboxRunner>,
    snapshot_store: Option<SnapshotStore>,
    style: SnapshotStyle,
) -> Arc<dyn ExecBackend> {
    Arc::new(crate::remote::SandboxBackend::new(
        name,
        cwd,
        task_id,
        persistent,
        runner,
        snapshot_store,
        style,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_is_the_default() {
        assert_eq!(resolve("").unwrap().name(), "local");
        assert_eq!(resolve(" local ").unwrap().name(), "local");
    }

    #[test]
    fn docker_is_registered() {
        assert_eq!(resolve("docker").unwrap().name(), "docker");
        assert_eq!(check_requirements("local"), Ok(()));
    }

    #[test]
    fn remote_backends_resolve_and_unknown_fails_explicitly() {
        for name in ["ssh", "modal", "daytona", "vercel_sandbox"] {
            assert_eq!(resolve(name).unwrap().name(), name);
        }
        let error = resolve("bogus").err().expect("unknown");
        assert!(
            error
                .to_string()
                .starts_with("Unknown environment type: bogus. Use 'local'")
        );
    }

    struct SshBinariesProbe;

    impl requirements::RequirementProbe for SshBinariesProbe {
        fn env(&self, _name: &str) -> Option<String> {
            None
        }

        fn find_binary(&self, name: &str) -> Option<PathBuf> {
            matches!(name, "ssh" | "scp").then(|| PathBuf::from(name))
        }

        fn probe_binary(&self, _binary: &Path, _arg: &str) -> bool {
            false
        }
    }

    #[test]
    fn requirement_errors_are_actionable() {
        let error = check_requirements("ssh").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SSH host and user are not configured")
        );
        let config = TerminalConfig {
            ssh_host: "box".into(),
            ssh_user: "dev".into(),
            ..TerminalConfig::default()
        };
        let probe = SshBinariesProbe;
        assert_eq!(check_requirements_with("ssh", &config, &probe), Ok(()));
    }
}
