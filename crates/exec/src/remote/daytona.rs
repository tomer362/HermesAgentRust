//! The `daytona` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/daytona.py`). Preferred sandbox cwd is `/home/daytona`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::remote::sdk::{self};
use crate::remote::{
    RemoteOutput, RemoteRequest, SandboxBackend, SandboxPrepare, SandboxRunner, SnapshotStyle,
};
use crate::shell_state::shell_quote;

pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
pub const DEFAULT_CWD: &str = "/home/daytona";
pub const DEFAULT_REMOTE_HOME: &str = "/root";

#[derive(Clone, Debug, PartialEq)]
pub struct DaytonaConfig {
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
}

impl Default for DaytonaConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 10240,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
        }
    }
}

/// Daytona clamps requested disk to its 10 GB platform limit (`disk_gib = min(ceil(disk/1024), 10)`).
pub fn disk_limit_mb(disk_mb: u64) -> u64 {
    let gib = disk_mb.div_ceil(1024).max(1);
    gib.min(10) * 1024
}

/// Sandbox resource shape in Daytona's SDK units: cpu passes through, memory is whole GiB
/// (at least 1), disk is whole GiB capped at 10.
pub fn shaped_resources(cpu: f64, memory_mb: u64, disk_mb: u64) -> (f64, u64, u64) {
    (
        cpu,
        memory_mb.div_ceil(1024).max(1),
        disk_limit_mb(disk_mb) / 1024,
    )
}

/// Persistent lookup name and label (`hermes-<task_id>`, `hermes_task_id=<task_id>`).
pub fn sandbox_name(task_id: &str) -> String {
    format!("hermes-{task_id}")
}

/// Resolve the remote home and cwd from the SDK's `$HOME` detection (`echo $HOME`), matching
/// upstream: a non-empty absolute home becomes the remote home and `~`/`/home/daytona` cwd.
pub fn resolve_remote_home_cwd(
    detected_home: Option<&str>,
    requested_cwd: &str,
) -> (String, String) {
    let valid_home = detected_home
        .map(str::trim)
        .filter(|home| home.starts_with('/'));
    let home = valid_home.unwrap_or(DEFAULT_REMOTE_HOME).to_owned();
    let cwd = if matches!(requested_cwd, "~" | DEFAULT_CWD) && valid_home.is_some() {
        home.clone()
    } else {
        requested_cwd.to_owned()
    };
    (home, cwd)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DaytonaCreateRequest {
    pub image: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub cpu: f64,
    pub memory_gib: u64,
    pub disk_gib: u64,
    pub auto_stop_interval: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaytonaCommandResult {
    pub result: String,
    pub exit_code: i64,
}

/// Injectable low-level Daytona SDK seam (`Daytona`, `sandbox.process.exec`,
/// `sandbox.fs.upload_file`/`set_file_permissions`/`delete_file`, `stop`/`delete`).
pub trait DaytonaSdk: Send + Sync {
    fn get_by_name(&self, name: &str) -> Result<Option<String>, String>;
    fn list_by_label(
        &self,
        label_key: &str,
        label_value: &str,
        limit: usize,
    ) -> Result<Vec<String>, String>;
    fn start(&self, sandbox_id: &str) -> Result<(), String>;
    fn create(&self, request: &DaytonaCreateRequest) -> Result<String, String>;
    fn exec(
        &self,
        sandbox_id: &str,
        command: &str,
        timeout_secs: u64,
    ) -> Result<DaytonaCommandResult, String>;
    fn upload_bytes(&self, sandbox_id: &str, path: &str, bytes: &[u8]) -> Result<(), String>;
    fn set_file_permissions(&self, sandbox_id: &str, path: &str, mode: &str) -> Result<(), String>;
    fn delete_file(&self, sandbox_id: &str, path: &str) -> Result<(), String>;
    fn stop(&self, sandbox_id: &str) -> Result<(), String>;
    fn delete(&self, sandbox_id: &str) -> Result<(), String>;
}

/// Bounded native Daytona SDK adapter: persistent named/legacy label resume, shaped resources,
/// `$HOME` detection, payload stdin staged through the file API with 0600 permissions and a
/// shell redirect that unlinks the staged file before the command runs.
pub struct DaytonaSdkRunner {
    sdk: Arc<dyn DaytonaSdk>,
    sandbox_id: Mutex<Option<String>>,
    remote_home: Mutex<Option<String>>,
    cwd: Mutex<Option<String>>,
}

impl DaytonaSdkRunner {
    pub fn new(sdk: Arc<dyn DaytonaSdk>) -> Self {
        Self {
            sdk,
            sandbox_id: Mutex::new(None),
            remote_home: Mutex::new(None),
            cwd: Mutex::new(None),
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
            .ok_or_else(|| "Daytona sandbox is not prepared".to_owned())
    }

    fn resume_existing(&self, task_id: &str) -> Option<String> {
        let name = sandbox_name(task_id);
        if let Ok(Some(id)) = self.sdk.get_by_name(&name)
            && self.sdk.start(&id).is_ok()
        {
            return Some(id);
        }
        if let Ok(ids) = self.sdk.list_by_label("hermes_task_id", task_id, 1)
            && let Some(id) = ids.into_iter().next()
            && self.sdk.start(&id).is_ok()
        {
            return Some(id);
        }
        None
    }
}

#[async_trait]
impl SandboxRunner for DaytonaSdkRunner {
    fn prepare(&self, spec: &SandboxPrepare) -> std::io::Result<()> {
        let mut sandbox = if spec.persistent {
            self.resume_existing(&spec.task_id)
        } else {
            None
        };
        if sandbox.is_none() {
            let (cpu, memory_gib, disk_gib) =
                shaped_resources(spec.cpu, spec.memory_mb, spec.disk_mb);
            let mut labels = BTreeMap::new();
            labels.insert("hermes_task_id".to_owned(), spec.task_id.clone());
            sandbox = Some(
                self.sdk
                    .create(&DaytonaCreateRequest {
                        image: spec.image.clone(),
                        name: sandbox_name(&spec.task_id),
                        labels,
                        cpu,
                        memory_gib,
                        disk_gib,
                        auto_stop_interval: 0,
                    })
                    .map_err(std::io::Error::other)?,
            );
        }
        let sandbox_id = sandbox.ok_or_else(|| {
            std::io::Error::other("Daytona sandbox creation returned no sandbox id")
        })?;
        let detected_home = self
            .sdk
            .exec(&sandbox_id, "echo $HOME", 30)
            .ok()
            .map(|result| result.result.trim().to_owned())
            .filter(|home| !home.is_empty());
        let (remote_home, cwd) = resolve_remote_home_cwd(detected_home.as_deref(), &spec.cwd);
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sandbox_id);
        *self
            .remote_home
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(remote_home);
        *self
            .cwd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cwd);
        Ok(())
    }

    async fn execute(&self, request: &RemoteRequest) -> std::io::Result<RemoteOutput> {
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let mut script = sdk::export_env_prefix(&request.command, &request.env);
        if let Some(stdin_data) = request
            .stdin_data
            .as_deref()
            .filter(|data| !data.is_empty())
        {
            let path = sdk::staged_stdin_path("/tmp");
            self.sdk
                .upload_bytes(&sandbox_id, &path, stdin_data.as_bytes())
                .map_err(std::io::Error::other)?;
            self.sdk
                .set_file_permissions(&sandbox_id, &path, "600")
                .map_err(std::io::Error::other)?;
            script = sdk::redirect_stdin_from_file(&script, &path);
        }
        let shell_command = sdk::quoted_bash_command(&script, request.login);
        let result = self
            .sdk
            .exec(&sandbox_id, &shell_command, request.timeout.max(1))
            .map_err(std::io::Error::other)?;
        Ok(RemoteOutput {
            output: result.result,
            exit_code: result.exit_code,
        })
    }

    async fn stop(&self, persistent: bool) -> std::io::Result<()> {
        let Some(sandbox_id) = self.sandbox_id() else {
            return Ok(());
        };
        let result = if persistent {
            self.sdk.stop(&sandbox_id)
        } else {
            self.sdk.delete(&sandbox_id)
        };
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        result.map_err(std::io::Error::other)
    }

    fn remote_home(&self) -> Option<String> {
        self.remote_home
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn upload_file(
        &self,
        host_path: &std::path::Path,
        remote_path: &str,
    ) -> std::io::Result<()> {
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let bytes = std::fs::read(host_path)?;
        let parent = std::path::Path::new(remote_path)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_owned());
        self.sdk
            .exec(
                &sandbox_id,
                &format!("mkdir -p {}", shell_quote(&parent)),
                30,
            )
            .map_err(std::io::Error::other)?;
        self.sdk
            .upload_bytes(&sandbox_id, remote_path, &bytes)
            .map_err(std::io::Error::other)
    }

    async fn delete_files(&self, remote_paths: &[String]) -> std::io::Result<()> {
        if remote_paths.is_empty() {
            return Ok(());
        }
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let quoted: Vec<String> = remote_paths.iter().map(|path| shell_quote(path)).collect();
        self.sdk
            .exec(&sandbox_id, &format!("rm -f -- {}", quoted.join(" ")), 15)
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}

pub fn backend(config: DaytonaConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let spec = SandboxPrepare {
        backend: "daytona",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: None,
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: disk_limit_mb(config.disk_mb),
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    // Daytona persistence is runner-managed (stop + named resume), not snapshot files.
    SandboxBackend::new(
        "daytona",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        None,
        SnapshotStyle::None,
    )
    .with_spec(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_is_capped_to_ten_gb_and_cwd_defaults() {
        assert_eq!(disk_limit_mb(5120), 5120);
        assert_eq!(disk_limit_mb(51200), 10240);
        assert_eq!(disk_limit_mb(10), 1024);
        let config = DaytonaConfig::default();
        assert_eq!(config.cwd, "/home/daytona");
        assert_eq!(config.image, DEFAULT_IMAGE);
    }

    #[test]
    fn resources_labels_home_and_cwd_match_upstream_rules() {
        assert_eq!(shaped_resources(1.0, 5120, 51200), (1.0, 5, 10));
        assert_eq!(shaped_resources(2.0, 10, 10), (2.0, 1, 1));
        assert_eq!(shaped_resources(1.0, 1025, 1025), (1.0, 2, 2));
        assert_eq!(sandbox_name("default"), "hermes-default");
        assert_eq!(
            resolve_remote_home_cwd(Some("/home/daytona"), "~"),
            ("/home/daytona".into(), "/home/daytona".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(Some("/root"), "/home/daytona"),
            ("/root".into(), "/root".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(Some("/srv/home"), "/work"),
            ("/srv/home".into(), "/work".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(None, "~"),
            (DEFAULT_REMOTE_HOME.into(), "~".into())
        );
        // Relative or empty home detection falls back to /root.
        assert_eq!(
            resolve_remote_home_cwd(Some("relative"), "~"),
            (DEFAULT_REMOTE_HOME.into(), "~".into())
        );
    }

    #[derive(Default)]
    struct FakeDaytonaSdk {
        named: Mutex<Option<String>>,
        legacy: Mutex<Vec<String>>,
        created: Mutex<Vec<DaytonaCreateRequest>>,
        starts: Mutex<Vec<String>>,
        execs: Mutex<Vec<(String, String, u64)>>,
        uploads: Mutex<Vec<(String, String, Vec<u8>)>>,
        permissions: Mutex<Vec<(String, String, String)>>,
        stopped: Mutex<Vec<String>>,
        deleted: Mutex<Vec<String>>,
        home_output: Mutex<String>,
    }

    impl DaytonaSdk for FakeDaytonaSdk {
        fn get_by_name(&self, _name: &str) -> Result<Option<String>, String> {
            Ok(self.named.lock().unwrap().clone())
        }

        fn list_by_label(
            &self,
            _label_key: &str,
            _label_value: &str,
            _limit: usize,
        ) -> Result<Vec<String>, String> {
            Ok(self.legacy.lock().unwrap().clone())
        }

        fn start(&self, sandbox_id: &str) -> Result<(), String> {
            self.starts.lock().unwrap().push(sandbox_id.to_owned());
            Ok(())
        }

        fn create(&self, request: &DaytonaCreateRequest) -> Result<String, String> {
            self.created.lock().unwrap().push(request.clone());
            Ok("created-1".to_owned())
        }

        fn exec(
            &self,
            sandbox_id: &str,
            command: &str,
            timeout_secs: u64,
        ) -> Result<DaytonaCommandResult, String> {
            self.execs.lock().unwrap().push((
                sandbox_id.to_owned(),
                command.to_owned(),
                timeout_secs,
            ));
            if command == "echo $HOME" {
                Ok(DaytonaCommandResult {
                    result: self.home_output.lock().unwrap().clone(),
                    exit_code: 0,
                })
            } else {
                Ok(DaytonaCommandResult {
                    result: "done".to_owned(),
                    exit_code: 7,
                })
            }
        }

        fn upload_bytes(&self, sandbox_id: &str, path: &str, bytes: &[u8]) -> Result<(), String> {
            self.uploads.lock().unwrap().push((
                sandbox_id.to_owned(),
                path.to_owned(),
                bytes.to_vec(),
            ));
            Ok(())
        }

        fn set_file_permissions(
            &self,
            sandbox_id: &str,
            path: &str,
            mode: &str,
        ) -> Result<(), String> {
            self.permissions.lock().unwrap().push((
                sandbox_id.to_owned(),
                path.to_owned(),
                mode.to_owned(),
            ));
            Ok(())
        }

        fn delete_file(&self, _sandbox_id: &str, _path: &str) -> Result<(), String> {
            Ok(())
        }

        fn stop(&self, sandbox_id: &str) -> Result<(), String> {
            self.stopped.lock().unwrap().push(sandbox_id.to_owned());
            Ok(())
        }

        fn delete(&self, sandbox_id: &str) -> Result<(), String> {
            self.deleted.lock().unwrap().push(sandbox_id.to_owned());
            Ok(())
        }
    }

    fn prepare_spec(persistent: bool) -> SandboxPrepare {
        SandboxPrepare {
            backend: "daytona",
            task_id: "task1".to_owned(),
            cwd: "~".to_owned(),
            image: DEFAULT_IMAGE.to_owned(),
            runtime: None,
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent,
            restore_snapshot: None,
        }
    }

    #[test]
    fn daytona_runner_resumes_named_then_legacy_and_resolves_home_cwd() {
        let sdk = Arc::new(FakeDaytonaSdk::default());
        *sdk.named.lock().unwrap() = Some("named-1".to_owned());
        *sdk.home_output.lock().unwrap() = "/home/daytona\n".to_owned();
        let runner = DaytonaSdkRunner::new(sdk.clone());
        runner.prepare(&prepare_spec(true)).unwrap();
        assert_eq!(runner.sandbox_id().as_deref(), Some("named-1"));
        assert_eq!(
            sdk.starts.lock().unwrap().as_slice(),
            &["named-1".to_owned()]
        );
        assert!(sdk.created.lock().unwrap().is_empty());
        assert_eq!(runner.remote_home().as_deref(), Some("/home/daytona"));
        assert_eq!(
            sdk.execs.lock().unwrap()[0],
            ("named-1".to_owned(), "echo $HOME".to_owned(), 30)
        );

        let sdk = Arc::new(FakeDaytonaSdk::default());
        *sdk.legacy.lock().unwrap() = vec!["legacy-1".to_owned()];
        *sdk.home_output.lock().unwrap() = "/srv/home".to_owned();
        let runner = DaytonaSdkRunner::new(sdk.clone());
        runner.prepare(&prepare_spec(true)).unwrap();
        assert_eq!(runner.sandbox_id().as_deref(), Some("legacy-1"));
        assert_eq!(
            sdk.starts.lock().unwrap().as_slice(),
            &["legacy-1".to_owned()]
        );
        assert_eq!(runner.remote_home().as_deref(), Some("/srv/home"));
    }

    #[test]
    fn daytona_runner_creates_shaped_sandbox_and_stages_stdin_with_redirect() {
        let sdk = Arc::new(FakeDaytonaSdk::default());
        *sdk.home_output.lock().unwrap() = "/home/daytona".to_owned();
        let runner = DaytonaSdkRunner::new(sdk.clone());
        runner.prepare(&prepare_spec(false)).unwrap();
        let created = sdk.created.lock().unwrap();
        assert_eq!(created[0].name, "hermes-task1");
        assert_eq!(created[0].image, DEFAULT_IMAGE);
        assert_eq!(
            created[0].labels.get("hermes_task_id").map(String::as_str),
            Some("task1")
        );
        assert_eq!(
            (created[0].cpu, created[0].memory_gib, created[0].disk_gib),
            (1.0, 5, 10)
        );
        assert_eq!(created[0].auto_stop_interval, 0);
        drop(created);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let request = RemoteRequest {
            command: "cat".to_owned(),
            cwd: "/home/daytona".to_owned(),
            timeout: 42,
            login: true,
            env: vec![("A".to_owned(), "1".to_owned())],
            stdin_data: Some("secret-input".to_owned()),
        };
        let output = runtime.block_on(runner.execute(&request)).unwrap();
        assert_eq!(output.exit_code, 7);
        assert_eq!(output.output, "done");
        let uploads = sdk.uploads.lock().unwrap();
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].0, "created-1");
        assert!(uploads[0].1.starts_with("/tmp/.hermes-stdin-"));
        assert_eq!(uploads[0].2, b"secret-input");
        let staged = uploads[0].1.clone();
        drop(uploads);
        let permissions = sdk.permissions.lock().unwrap();
        assert_eq!(
            permissions[0],
            ("created-1".to_owned(), staged.clone(), "600".to_owned())
        );
        drop(permissions);
        let execs = sdk.execs.lock().unwrap();
        let (_, command, timeout) = execs.last().unwrap();
        assert_eq!(*timeout, 42);
        assert!(
            command.starts_with("bash -l -c 'exec 0< /tmp/.hermes-stdin-"),
            "{command}"
        );
        assert!(command.contains("rm -f -- "), "{command}");
        assert!(command.contains(&staged), "{command}");
        assert!(command.contains("export A=1"), "{command}");
        assert!(command.contains("cat"), "{command}");
        drop(execs);

        runtime.block_on(runner.stop(false)).unwrap();
        assert_eq!(*sdk.deleted.lock().unwrap(), vec!["created-1".to_owned()]);
        assert!(sdk.stopped.lock().unwrap().is_empty());

        let sdk = Arc::new(FakeDaytonaSdk::default());
        *sdk.named.lock().unwrap() = Some("named-2".to_owned());
        let runner = DaytonaSdkRunner::new(sdk.clone());
        runner.prepare(&prepare_spec(true)).unwrap();
        runtime.block_on(runner.stop(true)).unwrap();
        assert_eq!(*sdk.stopped.lock().unwrap(), vec!["named-2".to_owned()]);
        assert!(sdk.deleted.lock().unwrap().is_empty());
    }
}
