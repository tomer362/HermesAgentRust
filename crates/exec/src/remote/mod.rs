//! Injectable remote-sandbox seams for the cloud terminal backends (Modal, Daytona, Vercel) and
//! shared helpers. No vendor SDK is bundled: callers inject a [`SandboxRunner`] (the real SDK
//! adapter would live outside this port) or get an explicit requirement error.

pub mod daytona;
pub mod modal;
pub mod profile_sync;
pub mod sdk;
pub mod snapshots;
pub mod ssh;
pub mod ssh_sync;
pub mod vercel;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use crate::backend::{CommandSpec, ExecBackend, ExecError, RawOutcome, Signal, Spawned};
use crate::capture::Collector;
use crate::remote::profile_sync::{now_secs, profile_sync_plan};
use crate::remote::ssh_sync::{FileSyncManager, SyncTransport};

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

/// Sandbox lifecycle request sent once before the first command (`create` / persistent resume /
/// snapshot restore). A runner adapter translates it to its SDK/API or test fake.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxPrepare {
    pub backend: &'static str,
    pub task_id: String,
    pub cwd: String,
    pub image: String,
    pub runtime: Option<String>,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent: bool,
    /// Snapshot id to restore from; `None` creates/resumes a fresh sandbox.
    pub restore_snapshot: Option<String>,
}

/// Injectable execution seam for cloud sandboxes. The shipped default fails with the backend's
/// requirement error; tests and SDK adapters provide a real runner.
#[async_trait]
pub trait SandboxRunner: Send + Sync {
    async fn execute(&self, request: &RemoteRequest) -> io::Result<RemoteOutput>;

    /// Create or resume the sandbox (restoring `restore_snapshot` when present). Runs once
    /// before the first command; runners that manage their sandbox in `execute` keep the
    /// default no-op.
    fn prepare(&self, _spec: &SandboxPrepare) -> io::Result<()> {
        Ok(())
    }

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

    /// Detected remote home used to place the synced `.hermes` tree; `None` falls back to the
    /// backend's configured default home.
    fn remote_home(&self) -> Option<String> {
        None
    }

    /// Upload one host file to a remote path (profile sync). Runners without file APIs say so.
    async fn upload_file(&self, _host_path: &Path, _remote_path: &str) -> io::Result<()> {
        Err(file_sync_unsupported("upload_file"))
    }

    /// Upload many files in one operation; default loops [`Self::upload_file`].
    async fn bulk_upload_files(&self, files: &[(PathBuf, String)]) -> io::Result<()> {
        for (host_path, remote_path) in files {
            self.upload_file(host_path, remote_path).await?;
        }
        Ok(())
    }

    async fn delete_files(&self, _remote_paths: &[String]) -> io::Result<()> {
        Err(file_sync_unsupported("delete_files"))
    }

    /// Download the remote `.hermes` tree as a tar archive to `dest` (sync-back).
    async fn download_archive(&self, _dest: &Path) -> io::Result<()> {
        Err(file_sync_unsupported("download_archive"))
    }
}

fn file_sync_unsupported(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("this sandbox runner has no file sync ({operation})"),
    )
}

struct SandboxTransport {
    runner: Arc<dyn SandboxRunner>,
}

#[async_trait]
impl SyncTransport for SandboxTransport {
    async fn upload(&self, host_path: &Path, remote_path: &str) -> io::Result<()> {
        self.runner.upload_file(host_path, remote_path).await
    }

    async fn delete(&self, remote_paths: &[String]) -> io::Result<()> {
        self.runner.delete_files(remote_paths).await
    }

    async fn bulk_upload(&self, files: &[(PathBuf, String)]) -> io::Result<()> {
        self.runner.bulk_upload_files(files).await
    }

    async fn bulk_download(&self, dest: &Path) -> io::Result<()> {
        self.runner.download_archive(dest).await
    }

    /// Retry backoff is host-driven (no implicit wall-clock sleeps in sandbox tests).
    async fn sleep(&self, _seconds: u64) {}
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

    fn prepare(&self, _spec: &SandboxPrepare) -> io::Result<()> {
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
    /// Self-managed persistence by the runner (Daytona stop/resume): no snapshot store calls.
    None,
}

#[derive(Clone, Debug)]
struct ProfileSyncConfig {
    profile: PathBuf,
    credential_files: Vec<String>,
    fallback_remote_home: String,
    max_bytes: u64,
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
    spec: Option<SandboxPrepare>,
    prepared: AtomicBool,
    prepare_lock: Mutex<()>,
    profile_sync: Mutex<Option<ProfileSyncConfig>>,
    sync_manager: Mutex<Option<Arc<FileSyncManager>>>,
    sync_lock: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            spec: None,
            prepared: AtomicBool::new(false),
            prepare_lock: Mutex::new(()),
            profile_sync: Mutex::new(None),
            sync_manager: Mutex::new(None),
            sync_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Attach the lifecycle descriptor sent to [`SandboxRunner::prepare`].
    pub fn with_spec(mut self, spec: SandboxPrepare) -> Self {
        self.spec = Some(spec);
        self
    }

    /// Mirror profile skills, configured credential files and cache dirs under
    /// `<remote_home>/.hermes` before commands and sync changed remote state back on cleanup.
    pub fn with_profile_sync(
        self,
        profile: PathBuf,
        credential_files: Vec<String>,
        fallback_remote_home: impl Into<String>,
        max_bytes: u64,
    ) -> Self {
        if let Ok(mut guard) = self.profile_sync.lock() {
            *guard = Some(ProfileSyncConfig {
                profile,
                credential_files,
                fallback_remote_home: fallback_remote_home.into(),
                max_bytes,
            });
        }
        self
    }

    fn sync_manager(&self) -> Option<Arc<FileSyncManager>> {
        self.sync_manager
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn remote_sync_base(&self, config: &ProfileSyncConfig) -> String {
        let detected = self
            .runner
            .remote_home()
            .map(|home| home.trim().to_owned())
            .filter(|home| home.starts_with('/') && home != "/");
        let home = detected.unwrap_or_else(|| {
            let fallback = config.fallback_remote_home.trim().trim_end_matches('/');
            if fallback.is_empty() {
                "/root".to_owned()
            } else {
                fallback.to_owned()
            }
        });
        format!("{home}/.hermes")
    }

    async fn ensure_profile_sync(&self) -> Option<Arc<FileSyncManager>> {
        if let Some(manager) = self.sync_manager() {
            return Some(manager);
        }
        let config = self
            .profile_sync
            .lock()
            .ok()
            .and_then(|guard| guard.clone())?;
        let _guard = self.sync_lock.lock().await;
        if let Some(manager) = self.sync_manager() {
            return Some(manager);
        }
        self.prepare_once().ok()?;
        let remote_base = self.remote_sync_base(&config);
        let plan = profile_sync_plan(
            &config.profile,
            &remote_base,
            &config.credential_files,
            now_secs(),
        );
        let transport: Arc<dyn SyncTransport> = Arc::new(SandboxTransport {
            runner: Arc::clone(&self.runner),
        });
        let profile = config.profile.clone();
        let credentials = config.credential_files.clone();
        let base = remote_base.clone();
        let mut manager = FileSyncManager::new(
            move || profile_sync_plan(&profile, &base, &credentials, now_secs()).files,
            transport,
        )
        .with_max_bytes(config.max_bytes);
        manager.set_upload_only_host_paths(plan.upload_only);
        let manager = Arc::new(manager);
        if let Ok(mut guard) = self.sync_manager.lock() {
            *guard = Some(Arc::clone(&manager));
        }
        Some(manager)
    }

    async fn sync_profile(&self) {
        if let Some(manager) = self.ensure_profile_sync().await {
            let _ = manager.sync(false).await;
        }
    }

    /// Whether the one-time sandbox prepare/restore ran successfully.
    pub fn is_prepared(&self) -> bool {
        self.prepared.load(Ordering::Acquire)
    }

    fn restore_candidate(&self) -> Option<(String, bool)> {
        if !self.persistent {
            return None;
        }
        let store = self.snapshots.as_ref()?;
        match self.snapshot_style {
            SnapshotStyle::Modal => {
                let (snapshot, legacy) = store.modal_restore_candidate(&self.task_id);
                snapshot.map(|snapshot| (snapshot, legacy))
            }
            SnapshotStyle::Vercel => store.vercel_get(&self.task_id).map(|id| (id, false)),
            SnapshotStyle::None => None,
        }
    }

    fn drop_failed_restore(&self, snapshot_id: &str) {
        if let Some(store) = &self.snapshots {
            let _ = match self.snapshot_style {
                SnapshotStyle::Modal => store.modal_delete(&self.task_id, Some(snapshot_id)),
                SnapshotStyle::Vercel => store.vercel_delete(&self.task_id, snapshot_id),
                SnapshotStyle::None => Ok(()),
            };
        }
    }

    fn prepare_once(&self) -> io::Result<()> {
        if self.prepared.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = lock(&self.prepare_lock);
        if self.prepared.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(template) = &self.spec else {
            self.prepared.store(true, Ordering::Release);
            return Ok(());
        };
        let restore = self.restore_candidate();
        let mut attempt = template.clone();
        attempt.restore_snapshot = restore.as_ref().map(|(snapshot, _)| snapshot.clone());
        match self.runner.prepare(&attempt) {
            Ok(()) => {
                if let Some((snapshot, legacy)) = restore
                    && legacy
                    && let Some(store) = &self.snapshots
                {
                    // Successful legacy restore migrates the bare key to `direct:<task>`.
                    let _ = store.modal_store(&self.task_id, &snapshot);
                }
                self.prepared.store(true, Ordering::Release);
                Ok(())
            }
            Err(error) => {
                let Some((snapshot, _)) = restore else {
                    return Err(error);
                };
                // A failed restore falls back to a fresh sandbox and drops only that snapshot id.
                self.drop_failed_restore(&snapshot);
                attempt.restore_snapshot = None;
                self.runner.prepare(&attempt)?;
                self.prepared.store(true, Ordering::Release);
                Ok(())
            }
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
            stdin_data: spec.stdin_data.clone(),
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
        self.prepare_once()?;
        self.sync_profile().await;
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
        self.prepare_once()?;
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
        if let Some(manager) = self.sync_manager() {
            let _ = manager.sync_back().await;
        }
        if self.is_prepared()
            && self.persistent
            && matches!(
                self.snapshot_style,
                SnapshotStyle::Modal | SnapshotStyle::Vercel
            )
            && let Ok(Some(snapshot_id)) = self.runner.snapshot(&self.task_id).await
        {
            let _ = match self.snapshot_style {
                SnapshotStyle::Modal => self
                    .snapshots
                    .as_ref()
                    .map(|store| store.modal_store(&self.task_id, &snapshot_id)),
                SnapshotStyle::Vercel => self
                    .snapshots
                    .as_ref()
                    .map(|store| store.vercel_store(&self.task_id, &snapshot_id)),
                SnapshotStyle::None => None,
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

    #[derive(Default)]
    struct PrepareRunner {
        prepares: Mutex<Vec<SandboxPrepare>>,
        failures: Mutex<std::collections::VecDeque<bool>>,
        snapshots: Mutex<Vec<String>>,
        stops: Mutex<Vec<bool>>,
        executes: Mutex<usize>,
    }

    #[async_trait]
    impl SandboxRunner for PrepareRunner {
        async fn execute(&self, _request: &RemoteRequest) -> io::Result<RemoteOutput> {
            *self.executes.lock().unwrap() += 1;
            Ok(RemoteOutput {
                output: "ok".to_owned(),
                exit_code: 0,
            })
        }

        fn prepare(&self, spec: &SandboxPrepare) -> io::Result<()> {
            self.prepares.lock().unwrap().push(spec.clone());
            let fail = self.failures.lock().unwrap().pop_front().unwrap_or(false);
            if fail {
                Err(io::Error::other("snapshot restore failed"))
            } else {
                Ok(())
            }
        }

        async fn snapshot(&self, task_id: &str) -> io::Result<Option<String>> {
            self.snapshots.lock().unwrap().push(task_id.to_owned());
            Ok(Some("snap-new".to_owned()))
        }

        async fn stop(&self, persistent: bool) -> io::Result<()> {
            self.stops.lock().unwrap().push(persistent);
            Ok(())
        }
    }

    fn prepare_spec(backend: &'static str, task: &str, persistent: bool) -> SandboxPrepare {
        SandboxPrepare {
            backend,
            task_id: task.to_owned(),
            cwd: "/root".to_owned(),
            image: "image:1".to_owned(),
            runtime: None,
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent,
            restore_snapshot: None,
        }
    }

    fn run_spec() -> CommandSpec {
        CommandSpec {
            command: "echo hi".into(),
            cwd: PathBuf::from("/root"),
            timeout: 30,
            ..CommandSpec::default()
        }
    }

    #[tokio::test]
    async fn modal_failed_restore_falls_back_deletes_snapshot_and_prepares_once() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("modal_snapshots.json");
        std::fs::write(&store_path, r#"{"task-1":"snap-legacy"}"#).unwrap();
        let runner = Arc::new(PrepareRunner::default());
        runner.failures.lock().unwrap().push_back(true);
        let backend = SandboxBackend::new(
            "modal",
            "/root",
            "task-1",
            true,
            runner.clone(),
            Some(SnapshotStore::new(store_path.clone())),
            SnapshotStyle::Modal,
        )
        .with_spec(prepare_spec("modal", "task-1", true));
        assert!(!backend.is_prepared());
        backend.run(&run_spec()).await.unwrap();
        assert!(backend.is_prepared());
        backend.run(&run_spec()).await.unwrap();
        assert_eq!(*runner.executes.lock().unwrap(), 2);
        let prepares = runner.prepares.lock().unwrap().clone();
        assert_eq!(prepares.len(), 2, "prepare retried once with fresh sandbox");
        assert_eq!(prepares[0].restore_snapshot.as_deref(), Some("snap-legacy"));
        assert_eq!(prepares[1].restore_snapshot, None);
        assert_eq!(prepares[0].backend, "modal");
        assert_eq!(prepares[0].image, "image:1");
        assert_eq!(prepares[0].disk_mb, 51200);
        let store = SnapshotStore::new(store_path.clone());
        // Failed restore dropped the stale legacy snapshot; cleanup stored the new one namespaced.
        backend.cleanup().await;
        assert_eq!(
            store.modal_restore_candidate("task-1"),
            (Some("snap-new".to_owned()), false)
        );
        let raw = std::fs::read_to_string(&store_path).unwrap();
        assert!(!raw.contains("snap-legacy"), "{raw}");
        assert_eq!(*runner.stops.lock().unwrap(), vec![true]);
    }

    #[tokio::test]
    async fn modal_successful_legacy_restore_migrates_to_namespaced_key() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("modal_snapshots.json");
        std::fs::write(&store_path, r#"{"task-1":"snap-legacy"}"#).unwrap();
        let runner = Arc::new(PrepareRunner::default());
        let backend = SandboxBackend::new(
            "modal",
            "/root",
            "task-1",
            true,
            runner.clone(),
            Some(SnapshotStore::new(store_path.clone())),
            SnapshotStyle::Modal,
        )
        .with_spec(prepare_spec("modal", "task-1", true));
        backend.run(&run_spec()).await.unwrap();
        let prefers = runner.prepares.lock().unwrap().clone();
        assert_eq!(prefers.len(), 1);
        assert_eq!(prefers[0].restore_snapshot.as_deref(), Some("snap-legacy"));
        let store = SnapshotStore::new(store_path);
        assert_eq!(
            store.modal_restore_candidate("task-1"),
            (Some("snap-legacy".to_owned()), false)
        );
    }

    #[tokio::test]
    async fn vercel_failed_restore_only_drops_the_matching_task_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("vercel_sandbox_snapshots.json");
        let store = SnapshotStore::new(store_path.clone());
        store.vercel_store("task-1", "snap-1").unwrap();
        store.vercel_store("task-2", "snap-2").unwrap();
        let runner = Arc::new(PrepareRunner::default());
        runner.failures.lock().unwrap().push_back(true);
        let backend = SandboxBackend::new(
            "vercel_sandbox",
            "/vercel/sandbox",
            "task-1",
            true,
            runner.clone(),
            Some(SnapshotStore::new(store_path)),
            SnapshotStyle::Vercel,
        )
        .with_spec(prepare_spec("vercel_sandbox", "task-1", true));
        backend.run(&run_spec()).await.unwrap();
        let prepares = runner.prepares.lock().unwrap().clone();
        assert_eq!(prepares.len(), 2);
        assert_eq!(prepares[0].restore_snapshot.as_deref(), Some("snap-1"));
        assert_eq!(prepares[1].restore_snapshot, None);
        assert_eq!(store.vercel_get("task-1"), None);
        assert_eq!(store.vercel_get("task-2").as_deref(), Some("snap-2"));
    }

    #[tokio::test]
    async fn non_persistent_sandbox_skips_restore_and_snapshot_storage() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("modal_snapshots.json");
        let store = SnapshotStore::new(store_path.clone());
        store.modal_store("task-1", "snap-old").unwrap();
        let runner = Arc::new(PrepareRunner::default());
        let backend = SandboxBackend::new(
            "modal",
            "/root",
            "task-1",
            false,
            runner.clone(),
            Some(SnapshotStore::new(store_path.clone())),
            SnapshotStyle::Modal,
        )
        .with_spec(prepare_spec("modal", "task-1", false));
        backend.run(&run_spec()).await.unwrap();
        let prepares = runner.prepares.lock().unwrap().clone();
        assert_eq!(prepares[0].restore_snapshot, None);
        backend.cleanup().await;
        assert!(runner.snapshots.lock().unwrap().is_empty());
        assert_eq!(*runner.stops.lock().unwrap(), vec![false]);
        assert_eq!(
            store.modal_restore_candidate("task-1"),
            (Some("snap-old".to_owned()), false)
        );
    }

    #[tokio::test]
    async fn daytona_uses_runner_lifecycle_without_snapshot_store() {
        let runner = Arc::new(PrepareRunner::default());
        let backend = crate::remote::daytona::backend(
            crate::remote::daytona::DaytonaConfig {
                task_id: "task-9".into(),
                ..crate::remote::daytona::DaytonaConfig::default()
            },
            runner.clone(),
        );
        backend.run(&run_spec()).await.unwrap();
        let prepares = runner.prepares.lock().unwrap().clone();
        assert_eq!(prepares.len(), 1);
        assert_eq!(prepares[0].backend, "daytona");
        assert_eq!(prepares[0].task_id, "task-9");
        assert_eq!(prepares[0].disk_mb, 10240);
        backend.cleanup().await;
        assert!(runner.snapshots.lock().unwrap().is_empty());
        assert_eq!(*runner.stops.lock().unwrap(), vec![true]);
    }

    #[derive(Default)]
    struct SyncRunner {
        uploads: Mutex<Vec<(String, Vec<u8>)>>,
        deletes: Mutex<Vec<String>>,
        archive: Mutex<Option<Vec<u8>>>,
        commands: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SandboxRunner for SyncRunner {
        async fn execute(&self, request: &RemoteRequest) -> io::Result<RemoteOutput> {
            self.commands.lock().unwrap().push(request.command.clone());
            Ok(RemoteOutput {
                output: "ok".into(),
                exit_code: 0,
            })
        }

        fn remote_home(&self) -> Option<String> {
            Some("/home/vercel".into())
        }

        async fn upload_file(&self, host_path: &Path, remote_path: &str) -> io::Result<()> {
            let bytes = std::fs::read(host_path)?;
            self.uploads
                .lock()
                .unwrap()
                .push((remote_path.to_owned(), bytes));
            Ok(())
        }

        async fn delete_files(&self, remote_paths: &[String]) -> io::Result<()> {
            self.deletes
                .lock()
                .unwrap()
                .extend(remote_paths.iter().cloned());
            Ok(())
        }

        async fn download_archive(&self, dest: &Path) -> io::Result<()> {
            let archive = self.archive.lock().unwrap().clone().unwrap_or_default();
            std::fs::write(dest, archive)
        }
    }

    #[tokio::test]
    async fn sandbox_profile_sync_uploads_under_runner_home_and_syncs_back_skills_only() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
        std::fs::write(profile.join("skills/demo/SKILL.md"), "v1").unwrap();
        std::fs::write(profile.join("oauth.json"), "host-token").unwrap();
        let runner = Arc::new(SyncRunner::default());
        let backend = SandboxBackend::new(
            "vercel_sandbox",
            "/vercel/sandbox",
            "task-1",
            false,
            runner.clone(),
            None,
            SnapshotStyle::Vercel,
        )
        .with_profile_sync(
            profile.clone(),
            vec!["oauth.json".into()],
            "/root",
            1024 * 1024,
        );
        backend
            .run(&CommandSpec {
                command: "echo hi".into(),
                cwd: PathBuf::from("/vercel/sandbox"),
                timeout: 5,
                ..CommandSpec::default()
            })
            .await
            .unwrap();
        {
            let uploads = runner.uploads.lock().unwrap();
            let skill = uploads
                .iter()
                .find(|(path, _)| path == "/home/vercel/.hermes/skills/demo/SKILL.md")
                .expect("skill uploaded under detected remote home");
            assert_eq!(skill.1, b"v1");
            let credential = uploads
                .iter()
                .find(|(path, _)| path == "/home/vercel/.hermes/oauth.json")
                .expect("credential uploaded");
            assert_eq!(credential.1, b"host-token");
        }
        // Remote edits a skill and the upload-only credential; sync-back applies only the skill.
        let stage = dir.path().join("remote");
        std::fs::create_dir_all(stage.join("home/vercel/.hermes/skills/demo")).unwrap();
        std::fs::write(stage.join("home/vercel/.hermes/skills/demo/SKILL.md"), "v2").unwrap();
        std::fs::write(stage.join("home/vercel/.hermes/oauth.json"), "remote-evil").unwrap();
        let archive = crate::remote::ssh_sync::build_tar_archive(&[
            (
                stage.join("home/vercel/.hermes/skills/demo/SKILL.md"),
                "home/vercel/.hermes/skills/demo/SKILL.md".into(),
            ),
            (
                stage.join("home/vercel/.hermes/oauth.json"),
                "home/vercel/.hermes/oauth.json".into(),
            ),
        ])
        .unwrap();
        *runner.archive.lock().unwrap() = Some(archive);
        backend.cleanup().await;
        assert_eq!(
            std::fs::read_to_string(profile.join("skills/demo/SKILL.md")).unwrap(),
            "v2"
        );
        assert_eq!(
            std::fs::read_to_string(profile.join("oauth.json")).unwrap(),
            "host-token"
        );
        assert_eq!(runner.commands.lock().unwrap().len(), 1);
    }
}
