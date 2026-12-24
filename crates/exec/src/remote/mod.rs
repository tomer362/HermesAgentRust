//! Injectable remote-sandbox seams for the cloud terminal backends (Modal, Daytona, Vercel) and
//! shared helpers. No vendor SDK is bundled: callers inject a [`SandboxRunner`] (the real SDK
//! adapter would live outside this port) or get an explicit requirement error.

pub mod daytona;
pub mod modal;
pub mod snapshots;
pub mod ssh;
pub mod vercel;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use crate::backend::{CommandSpec, ExecBackend, ExecError, RawOutcome, Signal, Spawned};
use crate::capture::Collector;

/// One command sent to a remote sandbox runner.
#[derive(Clone, Debug)]
pub struct RemoteRequest {
    pub command: String,
    pub cwd: String,
    pub timeout: u64,
    pub login: bool,
    pub env: Vec<(String, String)>,
    /// Optional stdin payload (remote file ships carry base64 content here so secrets never
    /// enter command arguments).
    pub stdin_data: Option<String>,
}

/// Result of one remote command.
#[derive(Clone, Debug)]
pub struct RemoteOutput {
    pub output: String,
    pub exit_code: i64,
}

/// Injectable execution seam for cloud sandboxes. The shipped default fails with the backend's
/// requirement error; tests and SDK adapters provide a real runner.
#[async_trait]
pub trait SandboxRunner: Send + Sync {
    async fn execute(&self, request: &RemoteRequest) -> io::Result<RemoteOutput>;

    /// Start a background process; runners without background support say so.
    fn spawn(&self, _request: &RemoteRequest) -> io::Result<Spawned> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this sandbox runner has no background spawn",
        ))
    }

    fn signal(&self, _pid: u32, _signal: Signal) {}

    /// Snapshot the filesystem for persistent reuse; `None` when unsupported.
    async fn snapshot(&self, _task_id: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Terminate/stop the sandbox (`persistent` stops instead of deleting).
    async fn stop(&self, _persistent: bool) -> io::Result<()> {
        Ok(())
    }
}

/// Runner used when no SDK adapter is injected: reports the actionable requirement error.
pub struct UnavailableRunner {
    pub reason: String,
    pub hint: String,
}

impl UnavailableRunner {
    pub fn new(reason: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            hint: hint.into(),
        }
    }
}

fn unavailable(reason: &str, hint: &str) -> io::Error {
    io::Error::other(ExecError::Unavailable {
        reason: reason.to_owned(),
        hint: hint.to_owned(),
    })
}

#[async_trait]
impl SandboxRunner for UnavailableRunner {
    async fn execute(&self, _request: &RemoteRequest) -> io::Result<RemoteOutput> {
        Err(unavailable(&self.reason, &self.hint))
    }

    async fn stop(&self, _persistent: bool) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotStyle {
    Modal,
    Vercel,
}

/// Generic cloud sandbox backend: command execution and lifecycle delegate to its runner.
pub struct SandboxBackend {
    name: &'static str,
    cwd: String,
    task_id: String,
    persistent: bool,
    runner: Arc<dyn SandboxRunner>,
    snapshots: Option<snapshots::SnapshotStore>,
    snapshot_style: SnapshotStyle,
}

impl SandboxBackend {
    pub fn new(
        name: &'static str,
        cwd: impl Into<String>,
        task_id: impl Into<String>,
        persistent: bool,
        runner: Arc<dyn SandboxRunner>,
        snapshots: Option<snapshots::SnapshotStore>,
        snapshot_style: SnapshotStyle,
    ) -> Self {
        Self {
            name,
            cwd: cwd.into(),
            task_id: task_id.into(),
            persistent,
            runner,
            snapshots,
            snapshot_style,
        }
    }

    fn request(&self, spec: &CommandSpec) -> RemoteRequest {
        let cwd = if spec.cwd.as_os_str().is_empty() {
            self.cwd.clone()
        } else {
            spec.cwd.display().to_string()
        };
        RemoteRequest {
            command: spec.command.clone(),
            cwd,
            timeout: spec.timeout,
            login: spec.login,
            env: spec.env.clone(),
            stdin_data: None,
        }
    }
}

fn io_error(error: ExecError) -> io::Error {
    io::Error::other(error)
}

#[async_trait]
impl ExecBackend for SandboxBackend {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn run(&self, spec: &CommandSpec) -> io::Result<RawOutcome> {
        let request = self.request(spec);
        let result = self.runner.execute(&request).await?;
        let mut collector = Collector::with_spill(spec.spill_path.clone());
        collector.push(result.output.as_bytes());
        let output_total_chars = collector.total_chars();
        let (output, dropped_chars) = collector.render("");
        let full_output_path = collector.take_spill();
        Ok(RawOutcome {
            output,
            exit_code: result.exit_code,
            dropped_chars,
            full_output_path,
            output_total_chars,
        })
    }

    fn spawn(&self, spec: &CommandSpec) -> io::Result<Spawned> {
        self.runner.spawn(&self.request(spec))
    }

    fn signal(&self, pid: u32, signal: Signal) {
        self.runner.signal(pid, signal);
    }

    fn map_cwd(&self, host: &std::path::Path) -> PathBuf {
        if self.cwd.is_empty() {
            return host.to_path_buf();
        }
        // Preserve a recorded remote cwd observed inside the sandbox (after a `cd`);
        // only host workspace paths map onto the configured sandbox root.
        let text = host.to_string_lossy();
        if host.is_absolute() && (text == self.cwd || text.starts_with(&format!("{}/", self.cwd))) {
            return host.to_path_buf();
        }
        PathBuf::from(&self.cwd)
    }

    async fn cleanup(&self) {
        if let Some(store) = &self.snapshots
            && self.persistent
            && let Ok(Some(snapshot_id)) = self.runner.snapshot(&self.task_id).await
        {
            let _ = match self.snapshot_style {
                SnapshotStyle::Modal => store.modal_store(&self.task_id, &snapshot_id),
                SnapshotStyle::Vercel => store.vercel_store(&self.task_id, &snapshot_id),
            };
        }
        let _ = self.runner.stop(self.persistent).await;
    }
}

/// Map an error from backend construction/requirement checks into `io::Error`.
pub fn requirement_io_error(error: ExecError) -> io::Error {
    match error {
        ExecError::Unavailable { reason, hint } => unavailable(&reason, &hint),
        other => io_error(other),
    }
}

/// Build a default unavailable runner for a backend with a requirement reason.
pub fn unavailable_runner(
    reason: impl Into<String>,
    hint: impl Into<String>,
) -> Arc<dyn SandboxRunner> {
    Arc::new(UnavailableRunner::new(reason, hint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CommandSpec, ExecBackend};
    use crate::remote::snapshots::SnapshotStore;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        requests: Mutex<Vec<RemoteRequest>>,
        snapshots: Mutex<Vec<String>>,
        stops: Mutex<Vec<bool>>,
    }

    #[async_trait]
    impl SandboxRunner for FakeRunner {
        async fn execute(&self, request: &RemoteRequest) -> io::Result<RemoteOutput> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(RemoteOutput {
                output: format!("ran:{}", request.command),
                exit_code: 7,
            })
        }

        async fn snapshot(&self, task_id: &str) -> io::Result<Option<String>> {
            self.snapshots.lock().unwrap().push(task_id.to_owned());
            Ok(Some("snap-123".to_owned()))
        }

        async fn stop(&self, persistent: bool) -> io::Result<()> {
            self.stops.lock().unwrap().push(persistent);
            Ok(())
        }
    }

    #[tokio::test]
    async fn sandbox_backend_routes_requests_maps_cwd_and_persists_snapshot_on_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeRunner::default());
        let store_path = dir.path().join("vercel_sandbox_snapshots.json");
        let store = SnapshotStore::new(store_path.clone());
        let backend = SandboxBackend::new(
            "vercel_sandbox",
            "/vercel/sandbox",
            "task-1",
            true,
            runner.clone(),
            Some(SnapshotStore::new(store_path)),
            SnapshotStyle::Vercel,
        );
        assert_eq!(backend.name(), "vercel_sandbox");
        assert_eq!(
            backend.map_cwd(std::path::Path::new("/host/ws")),
            PathBuf::from("/vercel/sandbox")
        );
        let outcome = backend
            .run(&CommandSpec {
                command: "echo hi".into(),
                cwd: PathBuf::from("/vercel/sandbox"),
                timeout: 30,
                env: vec![("A".into(), "B".into())],
                ..CommandSpec::default()
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 7);
        assert_eq!(outcome.output, "ran:echo hi");
        {
            let requests = runner.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].cwd, "/vercel/sandbox");
            assert_eq!(requests[0].timeout, 30);
            assert_eq!(requests[0].env, vec![("A".to_owned(), "B".to_owned())]);
        }
        backend.cleanup().await;
        assert_eq!(store.vercel_get("task-1").as_deref(), Some("snap-123"));
        assert_eq!(*runner.snapshots.lock().unwrap(), vec!["task-1".to_owned()]);
        assert_eq!(*runner.stops.lock().unwrap(), vec![true]);
    }

    #[tokio::test]
    async fn unavailable_runner_returns_degraded_requirement_error() {
        let runner = UnavailableRunner::new("missing SDK", "install it");
        let backend = SandboxBackend::new(
            "modal",
            "/root",
            "default",
            false,
            Arc::new(runner),
            None,
            SnapshotStyle::Modal,
        );
        let error = backend
            .run(&CommandSpec {
                command: "true".into(),
                cwd: PathBuf::from("/root"),
                ..CommandSpec::default()
            })
            .await
            .unwrap_err();
        let inner = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ExecError>());
        assert!(matches!(
            inner,
            Some(ExecError::Unavailable { reason, hint }) if reason == "missing SDK" && hint == "install it"
        ));
    }
}
