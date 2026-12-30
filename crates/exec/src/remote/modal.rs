//! The `modal` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/modal.py`). Direct vs managed selection is resolved by
//! `requirements::resolve_modal_backend_state`; the SDK itself is not bundled.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;

use crate::remote::sdk::{self, MODAL_STDIN_CHUNK_SIZE};
use crate::remote::snapshots::SnapshotStore;
use crate::remote::{
    RemoteOutput, RemoteRequest, SandboxBackend, SandboxPrepare, SandboxRunner, SnapshotStyle,
};
use crate::shell_state::shell_quote;

pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
pub const MODAL_APP_NAME: &str = "hermes-agent";
pub const MODAL_CREATE_TIMEOUT_SECS: u64 = 3600;

#[derive(Clone, Debug, PartialEq)]
pub struct ModalConfig {
    pub image: String,
    pub cwd: String,
    pub modal_mode: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    /// Snapshot store file (`modal_snapshots.json`); None disables persistence.
    pub snapshot_store: Option<PathBuf>,
}

impl Default for ModalConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.to_owned(),
            cwd: "/root".to_owned(),
            modal_mode: "auto".to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

/// Pure Modal image resolution (`_resolve_modal_image`): `im-*` ids are snapshot images;
/// registry images get pip repaired (ensurepip) and Ubuntu/Debian registries also install
/// `python3`/`python3-venv` before Modal's bootstrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModalImageSpec {
    pub snapshot_id: Option<String>,
    pub registry: Option<String>,
    pub setup_dockerfile_commands: Vec<String>,
}

pub fn resolve_modal_image_spec(image_spec: &str) -> ModalImageSpec {
    if image_spec.starts_with("im-") {
        return ModalImageSpec {
            snapshot_id: Some(image_spec.to_owned()),
            registry: None,
            setup_dockerfile_commands: Vec::new(),
        };
    }
    let mut commands = vec![
        "RUN rm -rf /usr/local/lib/python*/site-packages/pip* 2>/dev/null; python -m ensurepip --upgrade --default-pip 2>/dev/null || true"
            .to_owned(),
    ];
    let lower = image_spec.to_ascii_lowercase();
    if lower.contains("ubuntu") || lower.contains("debian") {
        commands.insert(
            0,
            "RUN apt-get update -qq && apt-get install -y -qq python3 python3-venv > /dev/null 2>&1 || true"
                .to_owned(),
        );
    }
    ModalImageSpec {
        snapshot_id: None,
        registry: Some(image_spec.to_owned()),
        setup_dockerfile_commands: commands,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModalCreateRequest {
    pub image: ModalImageSpec,
    pub app_name: String,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModalProcessResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i64,
}

/// Streaming process handle returned by a low-level Modal SDK client
/// (`sandbox.exec(...)` / `proc.stdin.write` / `drain` / `write_eof` / `wait`).
pub trait ModalProcess: Send {
    fn write_stdin(&mut self, chunk: &[u8]) -> Result<(), String>;
    fn finish_stdin(&mut self) -> Result<(), String>;
    fn wait(&mut self) -> Result<ModalProcessResult, String>;
}

/// Injectable low-level Modal SDK seam: a production implementation wraps `modal.Sandbox`,
/// tests supply a deterministic fake that records requests/argv/stdin chunks.
pub trait ModalSdk: Send + Sync {
    fn create_sandbox(&self, request: &ModalCreateRequest) -> Result<String, String>;
    fn exec(
        &self,
        sandbox_id: &str,
        argv: &[String],
        timeout_secs: u64,
    ) -> Result<Box<dyn ModalProcess>, String>;
    fn snapshot_filesystem(&self, sandbox_id: &str) -> Result<Option<String>, String>;
    fn terminate(&self, sandbox_id: &str) -> Result<(), String>;
}

/// Bounded native Modal SDK adapter implementing [`SandboxRunner`] over a [`ModalSdk`].
/// Prepare creates/resumes/restores once, execution streams stdin in bounded chunks, uploads
/// base64-pipe through stdin, and snapshots/terminates through the SDK client.
pub struct ModalSdkRunner {
    sdk: Arc<dyn ModalSdk>,
    sandbox_id: Mutex<Option<String>>,
}

impl ModalSdkRunner {
    pub fn new(sdk: Arc<dyn ModalSdk>) -> Self {
        Self {
            sdk,
            sandbox_id: Mutex::new(None),
        }
    }

    pub fn sandbox_id(&self) -> Option<String> {
        self.sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn require_sandbox(&self) -> Result<String, String> {
        self.sandbox_id()
            .ok_or_else(|| "Modal sandbox is not prepared".to_owned())
    }

    fn run_script(
        &self,
        sandbox_id: &str,
        script: &str,
        stdin: Option<&str>,
        login: bool,
        timeout_secs: u64,
    ) -> Result<ModalProcessResult, String> {
        let argv = sdk::bash_argv(script, login);
        let mut process = self.sdk.exec(sandbox_id, &argv, timeout_secs)?;
        if let Some(payload) = stdin {
            for chunk in sdk::stdin_chunks(payload, MODAL_STDIN_CHUNK_SIZE) {
                process.write_stdin(&chunk)?;
            }
            process.finish_stdin()?;
        }
        process.wait()
    }

    fn exec_checked(
        &self,
        script: &str,
        stdin: Option<&str>,
        timeout_secs: u64,
    ) -> Result<String, String> {
        let sandbox_id = self.require_sandbox()?;
        let result = self.run_script(&sandbox_id, script, stdin, false, timeout_secs)?;
        if result.exit_code != 0 {
            return Err(format!(
                "Modal command failed (exit {}): {}",
                result.exit_code,
                result.stderr.trim()
            ));
        }
        Ok(result.stdout)
    }
}

#[async_trait]
impl SandboxRunner for ModalSdkRunner {
    async fn execute(&self, request: &RemoteRequest) -> std::io::Result<RemoteOutput> {
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let script = sdk::export_env_prefix(&request.command, &request.env);
        let timeout = request.timeout.max(1);
        let result = self
            .run_script(
                &sandbox_id,
                &script,
                request.stdin_data.as_deref(),
                request.login,
                timeout,
            )
            .map_err(std::io::Error::other)?;
        let output = match (result.stdout.as_str(), result.stderr.as_str()) {
            ("", stderr) => stderr.to_owned(),
            (stdout, "") => stdout.to_owned(),
            (stdout, stderr) => format!("{stdout}\n{stderr}"),
        };
        Ok(RemoteOutput {
            output,
            exit_code: result.exit_code,
        })
    }

    fn prepare(&self, spec: &SandboxPrepare) -> std::io::Result<()> {
        let image = match &spec.restore_snapshot {
            Some(snapshot) => ModalImageSpec {
                snapshot_id: Some(snapshot.clone()),
                registry: None,
                setup_dockerfile_commands: Vec::new(),
            },
            None => resolve_modal_image_spec(&spec.image),
        };
        let sandbox_id = self
            .sdk
            .create_sandbox(&ModalCreateRequest {
                image,
                app_name: MODAL_APP_NAME.to_owned(),
                timeout_secs: MODAL_CREATE_TIMEOUT_SECS,
            })
            .map_err(std::io::Error::other)?;
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sandbox_id);
        Ok(())
    }

    async fn snapshot(&self, _task_id: &str) -> std::io::Result<Option<String>> {
        let Some(sandbox_id) = self.sandbox_id() else {
            return Ok(None);
        };
        self.sdk
            .snapshot_filesystem(&sandbox_id)
            .map_err(std::io::Error::other)
    }

    async fn stop(&self, _persistent: bool) -> std::io::Result<()> {
        let Some(sandbox_id) = self.sandbox_id() else {
            return Ok(());
        };
        self.sdk
            .terminate(&sandbox_id)
            .map_err(std::io::Error::other)?;
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        Ok(())
    }

    async fn upload_file(
        &self,
        host_path: &std::path::Path,
        remote_path: &str,
    ) -> std::io::Result<()> {
        let bytes = std::fs::read(host_path)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let parent = std::path::Path::new(remote_path)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_owned());
        let command = format!(
            "mkdir -p {} && base64 -d > {}",
            shell_quote(&parent),
            shell_quote(remote_path)
        );
        self.exec_checked(&command, Some(&encoded), 30)
            .map(|_| ())
            .map_err(std::io::Error::other)
    }
}

/// Build a Modal backend over an injected runner (real SDK adapter or test fake).
pub fn backend(config: ModalConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    let spec = SandboxPrepare {
        backend: "modal",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: None,
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: config.disk_mb,
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    SandboxBackend::new(
        "modal",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        snapshots,
        SnapshotStyle::Modal,
    )
    .with_spec(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    type ExecCall = (String, Vec<String>, u64);

    #[derive(Clone)]
    struct FakeModalSdk {
        creates: Arc<Mutex<Vec<ModalCreateRequest>>>,
        execs: Arc<Mutex<Vec<ExecCall>>>,
        stdin: Arc<Mutex<Vec<u8>>>,
        finished: Arc<Mutex<usize>>,
        terminated: Arc<Mutex<Vec<String>>>,
        snapshot_result: Arc<Mutex<Option<String>>>,
        result: ModalProcessResult,
    }

    impl FakeModalSdk {
        fn new(result: ModalProcessResult) -> Self {
            Self {
                creates: Arc::new(Mutex::new(Vec::new())),
                execs: Arc::new(Mutex::new(Vec::new())),
                stdin: Arc::new(Mutex::new(Vec::new())),
                finished: Arc::new(Mutex::new(0)),
                terminated: Arc::new(Mutex::new(Vec::new())),
                snapshot_result: Arc::new(Mutex::new(Some("im-snap".to_owned()))),
                result,
            }
        }
    }

    struct FakeModalProcess {
        sdk: FakeModalSdk,
        result: ModalProcessResult,
    }

    impl ModalProcess for FakeModalProcess {
        fn write_stdin(&mut self, chunk: &[u8]) -> Result<(), String> {
            self.sdk.stdin.lock().unwrap().extend_from_slice(chunk);
            Ok(())
        }

        fn finish_stdin(&mut self) -> Result<(), String> {
            *self.sdk.finished.lock().unwrap() += 1;
            Ok(())
        }

        fn wait(&mut self) -> Result<ModalProcessResult, String> {
            Ok(self.result.clone())
        }
    }

    impl ModalSdk for FakeModalSdk {
        fn create_sandbox(&self, request: &ModalCreateRequest) -> Result<String, String> {
            self.creates.lock().unwrap().push(request.clone());
            Ok("sb-1".to_owned())
        }

        fn exec(
            &self,
            sandbox_id: &str,
            argv: &[String],
            timeout_secs: u64,
        ) -> Result<Box<dyn ModalProcess>, String> {
            self.execs
                .lock()
                .unwrap()
                .push((sandbox_id.to_owned(), argv.to_vec(), timeout_secs));
            Ok(Box::new(FakeModalProcess {
                sdk: self.clone(),
                result: self.result.clone(),
            }))
        }

        fn snapshot_filesystem(&self, _sandbox_id: &str) -> Result<Option<String>, String> {
            Ok(self.snapshot_result.lock().unwrap().clone())
        }

        fn terminate(&self, sandbox_id: &str) -> Result<(), String> {
            self.terminated.lock().unwrap().push(sandbox_id.to_owned());
            Ok(())
        }
    }

    #[test]
    fn modal_image_specs_resolve_snapshots_and_registry_setup() {
        let snapshot = resolve_modal_image_spec("im-123");
        assert_eq!(snapshot.snapshot_id.as_deref(), Some("im-123"));
        assert!(snapshot.setup_dockerfile_commands.is_empty());
        let ubuntu = resolve_modal_image_spec("ubuntu:24.04");
        assert_eq!(ubuntu.snapshot_id, None);
        assert_eq!(ubuntu.registry.as_deref(), Some("ubuntu:24.04"));
        assert_eq!(ubuntu.setup_dockerfile_commands.len(), 2);
        assert!(ubuntu.setup_dockerfile_commands[0].contains("apt-get"));
        assert!(ubuntu.setup_dockerfile_commands[1].contains("ensurepip"));
        let generic = resolve_modal_image_spec("nousresearch/hermes-sandbox:desktop");
        assert_eq!(generic.setup_dockerfile_commands.len(), 1);
        assert!(generic.setup_dockerfile_commands[0].contains("ensurepip"));
    }

    #[tokio::test]
    async fn modal_runner_prepares_restores_snapshots_uploads_and_stops() {
        let fake = FakeModalSdk::new(ModalProcessResult {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        });
        let sdk = Arc::new(fake.clone());
        let runner = ModalSdkRunner::new(sdk.clone());
        let spec = SandboxPrepare {
            backend: "modal",
            task_id: "t".to_owned(),
            cwd: "/root".to_owned(),
            image: "ubuntu:24.04".to_owned(),
            runtime: None,
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent: true,
            restore_snapshot: None,
        };
        runner.prepare(&spec).unwrap();
        assert_eq!(runner.sandbox_id().as_deref(), Some("sb-1"));
        {
            let creates = sdk.creates.lock().unwrap();
            assert_eq!(creates[0].app_name, MODAL_APP_NAME);
            assert_eq!(creates[0].timeout_secs, MODAL_CREATE_TIMEOUT_SECS);
            assert_eq!(creates[0].image.registry.as_deref(), Some("ubuntu:24.04"));
        }
        let restore = SandboxPrepare {
            restore_snapshot: Some("im-old".to_owned()),
            ..spec.clone()
        };
        runner.prepare(&restore).unwrap();
        {
            let creates = sdk.creates.lock().unwrap();
            assert_eq!(creates[1].image.snapshot_id.as_deref(), Some("im-old"));
            assert!(creates[1].image.registry.is_none());
        }
        assert_eq!(
            runner.snapshot("t").await.unwrap().as_deref(),
            Some("im-snap")
        );

        let host = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(host.path(), b"hello profile").unwrap();
        runner
            .upload_file(host.path(), "/root/.hermes/a b.txt")
            .await
            .unwrap();
        let decoded = {
            let execs = sdk.execs.lock().unwrap();
            let upload_exec = execs.last().unwrap();
            assert_eq!(upload_exec.0, "sb-1");
            assert_eq!(upload_exec.2, 30);
            let script = upload_exec.1.last().unwrap();
            assert!(script.contains("mkdir -p /root/.hermes"), "{script}");
            assert!(
                script.contains("base64 -d > '/root/.hermes/a b.txt'"),
                "{script}"
            );
            base64::engine::general_purpose::STANDARD
                .decode(sdk.stdin.lock().unwrap().clone())
                .unwrap()
        };
        assert_eq!(decoded, b"hello profile");
        assert_eq!(*sdk.finished.lock().unwrap(), 1);

        runner.stop(true).await.unwrap();
        assert_eq!(*sdk.terminated.lock().unwrap(), vec!["sb-1".to_owned()]);
        assert!(runner.sandbox_id().is_none());
    }

    #[tokio::test]
    async fn modal_runner_streams_large_stdin_chunks_and_joins_output() {
        let fake = FakeModalSdk::new(ModalProcessResult {
            stdout: "out".to_owned(),
            stderr: "err".to_owned(),
            exit_code: 0,
        });
        let sdk = Arc::new(fake.clone());
        let runner = ModalSdkRunner::new(sdk.clone());
        let spec = SandboxPrepare {
            backend: "modal",
            task_id: "t".to_owned(),
            cwd: "/root".to_owned(),
            image: "img".to_owned(),
            runtime: None,
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent: false,
            restore_snapshot: None,
        };
        runner.prepare(&spec).unwrap();
        let payload = "é".repeat(1_300_000); // 2.6 MB UTF-8 payload split across 3 chunks
        let result = runner
            .execute(&RemoteRequest {
                command: "cat".to_owned(),
                cwd: "/root".to_owned(),
                timeout: 45,
                login: true,
                env: vec![("A".to_owned(), "one two".to_owned())],
                stdin_data: Some(payload.clone()),
            })
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.output, "out\nerr");
        let execs = sdk.execs.lock().unwrap();
        let (_, argv, timeout) = &execs[0];
        assert_eq!(*timeout, 45);
        assert_eq!(argv[0], "bash");
        assert_eq!(argv[1], "-l");
        assert_eq!(argv[2], "-c");
        assert_eq!(argv[3], "export A='one two'\ncat");
        let stdin = sdk.stdin.lock().unwrap().clone();
        assert_eq!(stdin, payload.as_bytes());
        assert_eq!(*sdk.finished.lock().unwrap(), 1);
        assert!(stdin.len() > MODAL_STDIN_CHUNK_SIZE * 2);
    }

    #[test]
    fn defaults_match_upstream_modal_environment() {
        let config = ModalConfig::default();
        assert_eq!(config.image, DEFAULT_IMAGE);
        assert_eq!(config.cwd, "/root");
        assert_eq!(config.modal_mode, "auto");
        assert!(config.persistent_filesystem);
    }
}
