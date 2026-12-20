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

use crate::docker::{DockerBackend, DockerConfig};
use crate::local::LocalBackend;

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
    pub timeout: u64,
    /// Ask the local backend for a pseudo-terminal (background PTY sessions).
    pub pty: bool,
}

pub struct RawOutcome {
    pub output: String,
    pub exit_code: i64,
    /// Characters the bounded capture dropped between head and tail.
    pub dropped_chars: usize,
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

#[derive(Debug, PartialEq, Eq)]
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

/// Check upstream's terminal-backend requirements for `name` (currently the Docker CLI/daemon).
pub fn check_requirements(name: &str) -> Result<(), ExecError> {
    let name = name.trim();
    let name = if name.is_empty() { "local" } else { name };
    match name {
        "local" => Ok(()),
        "docker" => DockerBackend::new(DockerConfig::default()).check_requirements(),
        other if BACKEND_NAMES.contains(&other) => Err(ExecError::NotPorted(other.to_owned())),
        other => Err(ExecError::Unknown(other.to_owned())),
    }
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
    fn unported_and_unknown_backends_fail_explicitly() {
        for name in ["ssh", "modal", "daytona", "vercel_sandbox"] {
            let error = resolve(name).err().expect("unported");
            assert_eq!(error, ExecError::NotPorted(name.into()));
            assert!(error.to_string().contains("not ported"));
        }
        let error = resolve("bogus").err().expect("unknown");
        assert!(
            error
                .to_string()
                .starts_with("Unknown environment type: bogus. Use 'local'")
        );
    }
}
