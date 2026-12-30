//! The `vercel_sandbox` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/vercel_sandbox.py`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::remote::sdk;
use crate::remote::snapshots::SnapshotStore;
use crate::remote::{RemoteOutput, RemoteRequest, SandboxPrepare, SandboxRunner};
use crate::remote::{SandboxBackend, SnapshotStyle};
use crate::shell_state::shell_quote;

pub const DEFAULT_CWD: &str = "/vercel/sandbox";
pub const DEFAULT_IMAGE: &str = "vercel/sandbox/universal:latest";
pub const DEFAULT_DISK_MB: u64 = 51200;
pub const SUPPORTED_RUNTIMES: [&str; 3] = ["node24", "node22", "python3.13"];

#[derive(Clone, Debug, PartialEq)]
pub struct VercelConfig {
    pub runtime: String,
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    pub snapshot_store: Option<PathBuf>,
}

impl Default for VercelConfig {
    fn default() -> Self {
        Self {
            runtime: String::new(),
            image: DEFAULT_IMAGE.to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: DEFAULT_DISK_MB,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

pub fn is_supported_runtime(runtime: &str) -> bool {
    let runtime = runtime.trim();
    runtime.is_empty() || SUPPORTED_RUNTIMES.contains(&runtime)
}

/// Vercel rejects runtime and image together: a pinned runtime wins and drops the image.
pub fn create_kwargs(config: &VercelConfig) -> (Option<String>, Option<String>) {
    let runtime = config.runtime.trim();
    if runtime.is_empty() {
        (None, Some(config.image.clone()))
    } else {
        (Some(runtime.to_owned()), None)
    }
}

pub const CREATE_RETRY_ATTEMPTS: u32 = 3;
pub const TRANSIENT_STATUS_CODES: [u16; 7] = [408, 425, 429, 500, 502, 503, 504];
pub const RUNNING_WAIT_TIMEOUT_SECS: u64 = 30;

/// Upstream rejects configurable container disk other than the default shared setting.
pub fn verify_vercel_disk(disk_mb: u64) -> Result<(), String> {
    if disk_mb == 0 || disk_mb == DEFAULT_DISK_MB {
        Ok(())
    } else {
        Err(
            "Vercel Sandbox does not support configurable container_disk. Use the default shared setting."
                .to_owned(),
        )
    }
}

/// Error from the low-level Vercel SDK seam carrying transient-classification facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VercelSdkError {
    pub message: String,
    pub facts: ErrorFacts,
}

impl VercelSdkError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            facts: ErrorFacts::default(),
        }
    }

    pub fn transient(message: impl Into<String>, facts: ErrorFacts) -> Self {
        Self {
            message: message.into(),
            facts,
        }
    }
}

impl std::fmt::Display for VercelSdkError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for VercelSdkError {}

#[derive(Clone, Debug, PartialEq)]
pub struct VercelCreateRequest {
    pub runtime: Option<String>,
    pub image: Option<String>,
    pub cpu: f64,
    pub memory_mb: u64,
    pub timeout_secs: u64,
    pub snapshot_id: Option<String>,
}

impl VercelCreateRequest {
    /// Vercel rejects runtime+image together; a snapshot carries its own filesystem so it also
    /// drops runtime/image.
    pub fn from_prepare(spec: &SandboxPrepare) -> Self {
        let runtime = spec
            .runtime
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let image = if runtime.is_some() {
            None
        } else {
            Some(spec.image.clone())
        };
        let (runtime, image) = if spec.restore_snapshot.is_some() {
            (None, None)
        } else {
            (runtime, image)
        };
        Self {
            runtime,
            image,
            cpu: spec.cpu,
            memory_mb: spec.memory_mb,
            timeout_secs: 300,
            snapshot_id: spec.restore_snapshot.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VercelCommandResult {
    pub output: String,
    pub exit_code: i64,
}

/// Injectable low-level Vercel Sandbox SDK seam (`Sandbox.create`, `run_command`,
/// `write_files`, `snapshot`, `stop`, status refresh/wait).
pub trait VercelSdk: Send + Sync {
    fn create(&self, request: &VercelCreateRequest) -> Result<String, VercelSdkError>;
    fn sandbox_cwd(&self, sandbox_id: &str) -> Result<Option<String>, VercelSdkError>;
    fn status(&self, sandbox_id: &str) -> Result<String, VercelSdkError>;
    fn wait_running(&self, sandbox_id: &str, timeout_secs: u64) -> Result<(), VercelSdkError>;
    fn run_command(
        &self,
        sandbox_id: &str,
        program: &str,
        args: &[String],
        cwd: &str,
    ) -> Result<VercelCommandResult, VercelSdkError>;
    fn write_file(
        &self,
        sandbox_id: &str,
        path: &str,
        content: &[u8],
        mode: Option<u32>,
    ) -> Result<(), VercelSdkError>;
    fn snapshot(&self, sandbox_id: &str) -> Result<Option<String>, VercelSdkError>;
    fn stop(&self, sandbox_id: &str) -> Result<(), VercelSdkError>;
}

/// Resolve the sandbox workspace root, detected remote home and initial cwd using the same
/// rules as upstream `_attach_fresh_sandbox`/`_detect_remote_home`.
pub fn resolve_vercel_paths(
    sandbox_cwd: Option<&str>,
    requested_cwd: &str,
    detected_home: Option<&str>,
) -> (String, String, String) {
    let workspace_root = sandbox_cwd
        .map(str::trim)
        .filter(|cwd| cwd.starts_with('/'))
        .unwrap_or(DEFAULT_CWD)
        .to_owned();
    let remote_home = detected_home
        .map(str::trim)
        .filter(|home| home.starts_with('/'))
        .unwrap_or(workspace_root.as_str())
        .to_owned();
    let cwd = match requested_cwd {
        "~" => remote_home.clone(),
        "" | DEFAULT_CWD => workspace_root.clone(),
        other => other.to_owned(),
    };
    (workspace_root, remote_home, cwd)
}

fn is_terminal_vercel_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "aborted" | "failed" | "stopped"
    )
}

/// Bounded native Vercel SDK adapter: runtime/image create-kwargs rules with snapshot restore,
/// deterministic transient retries, wait-for-running, `$HOME`/cwd detection, stdin staged via
/// `write_files` (mode 0600) with retry and a shell redirect.
pub struct VercelSdkRunner {
    sdk: Arc<dyn VercelSdk>,
    sandbox_id: Mutex<Option<String>>,
    workspace_root: Mutex<String>,
    remote_home: Mutex<String>,
    cwd: Mutex<String>,
}

impl VercelSdkRunner {
    pub fn new(sdk: Arc<dyn VercelSdk>) -> Self {
        Self {
            sdk,
            sandbox_id: Mutex::new(None),
            workspace_root: Mutex::new(DEFAULT_CWD.to_owned()),
            remote_home: Mutex::new(DEFAULT_CWD.to_owned()),
            cwd: Mutex::new(DEFAULT_CWD.to_owned()),
        }
    }

    pub fn sandbox_id(&self) -> Option<String> {
        self.sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn resolved_cwd(&self) -> String {
        self.cwd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn require_sandbox(&self) -> Result<String, String> {
        self.sandbox_id()
            .ok_or_else(|| "Vercel sandbox is not attached".to_owned())
    }

    fn workspace_root(&self) -> String {
        self.workspace_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn wait_for_running(&self, sandbox_id: &str) -> Result<(), VercelSdkError> {
        let status = self.sdk.status(sandbox_id)?;
        let normalized = status.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized == "running" {
            return Ok(());
        }
        if is_terminal_vercel_status(&normalized) {
            return Err(VercelSdkError::new(format!(
                "Sandbox entered terminal state: {status}"
            )));
        }
        match self.sdk.wait_running(sandbox_id, RUNNING_WAIT_TIMEOUT_SECS) {
            Ok(()) => Ok(()),
            Err(error) => {
                let latest = self
                    .sdk
                    .status(sandbox_id)
                    .map(|status| status.trim().to_owned())
                    .unwrap_or_else(|_| status.clone());
                if is_terminal_vercel_status(&latest) {
                    Err(VercelSdkError::new(format!(
                        "Sandbox entered terminal state: {latest}"
                    )))
                } else {
                    Err(VercelSdkError::new(format!(
                        "Sandbox did not reach running state (last status: {latest}): {error}"
                    )))
                }
            }
        }
    }
}

#[async_trait]
impl SandboxRunner for VercelSdkRunner {
    fn prepare(&self, spec: &SandboxPrepare) -> std::io::Result<()> {
        verify_vercel_disk(spec.disk_mb).map_err(std::io::Error::other)?;
        let request = VercelCreateRequest::from_prepare(spec);
        let label = if request.snapshot_id.is_some() {
            "sandbox restore"
        } else {
            "sandbox create"
        };
        let sandbox_id = retry_transient(
            label,
            CREATE_RETRY_ATTEMPTS,
            || self.sdk.create(&request),
            |error| is_transient_error(&error.facts),
            |_, _, _, _| {},
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        self.wait_for_running(&sandbox_id)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let sandbox_cwd = self.sdk.sandbox_cwd(&sandbox_id).ok().flatten();
        let initial_root = sandbox_cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| cwd.starts_with('/'))
            .unwrap_or(DEFAULT_CWD)
            .to_owned();
        let detected_home = self
            .sdk
            .run_command(
                &sandbox_id,
                "sh",
                &["-lc".to_owned(), "printf %s \"$HOME\"".to_owned()],
                &initial_root,
            )
            .ok()
            .map(|result| result.output.trim().to_owned())
            .filter(|home| !home.is_empty());
        let (workspace_root, remote_home, cwd) =
            resolve_vercel_paths(sandbox_cwd.as_deref(), &spec.cwd, detected_home.as_deref());
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sandbox_id);
        *self
            .workspace_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = workspace_root;
        *self
            .remote_home
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = remote_home;
        *self
            .cwd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = cwd;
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
            retry_transient(
                "stdin upload",
                3,
                || {
                    self.sdk
                        .write_file(&sandbox_id, &path, stdin_data.as_bytes(), Some(0o600))
                },
                |error| is_transient_error(&error.facts),
                |_, _, _, _| {},
            )
            .map_err(|error| std::io::Error::other(error.to_string()))?;
            script = sdk::redirect_stdin_from_file(&script, &path);
        }
        let args = vec![if request.login { "-lc" } else { "-c" }.to_owned(), script];
        let workspace_root = self.workspace_root();
        let result = self
            .sdk
            .run_command(&sandbox_id, "bash", &args, &workspace_root)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let (output, exit_code) =
            sdk::decodable_result(Some(&result.output), Some(result.exit_code));
        Ok(RemoteOutput { output, exit_code })
    }

    async fn snapshot(&self, _task_id: &str) -> std::io::Result<Option<String>> {
        let Some(sandbox_id) = self.sandbox_id() else {
            return Ok(None);
        };
        self.sdk
            .snapshot(&sandbox_id)
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn stop(&self, _persistent: bool) -> std::io::Result<()> {
        let Some(sandbox_id) = self.sandbox_id() else {
            return Ok(());
        };
        self.sdk
            .stop(&sandbox_id)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        *self
            .sandbox_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        Ok(())
    }

    fn remote_home(&self) -> Option<String> {
        Some(
            self.remote_home
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )
    }

    async fn upload_file(
        &self,
        host_path: &std::path::Path,
        remote_path: &str,
    ) -> std::io::Result<()> {
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let bytes = std::fs::read(host_path)?;
        retry_transient(
            "write_files",
            3,
            || self.sdk.write_file(&sandbox_id, remote_path, &bytes, None),
            |error| is_transient_error(&error.facts),
            |_, _, _, _| {},
        )
        .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn delete_files(&self, remote_paths: &[String]) -> std::io::Result<()> {
        if remote_paths.is_empty() {
            return Ok(());
        }
        let sandbox_id = self.require_sandbox().map_err(std::io::Error::other)?;
        let quoted: Vec<String> = remote_paths.iter().map(|path| shell_quote(path)).collect();
        let script = format!("rm -f -- {}", quoted.join(" "));
        let result = self
            .sdk
            .run_command(
                &sandbox_id,
                "bash",
                &["-lc".to_owned(), script],
                &self.workspace_root(),
            )
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        if result.exit_code != 0 {
            return Err(std::io::Error::other(format!(
                "Vercel delete failed: {}",
                result.output.trim()
            )));
        }
        Ok(())
    }
}

/// Facts about an SDK/API error used for transient retry classification
/// (`_is_transient_vercel_error`): HTTP status, exception class names along the cause chain, and
/// whether the underlying error is a transport/network failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorFacts {
    pub status_codes: Vec<u16>,
    pub type_names: Vec<String>,
    pub transport: bool,
}

/// True when the error looks retryable (transient status, transport failure, or a rate-limit /
/// server-error class name anywhere in the cause chain).
pub fn is_transient_error(facts: &ErrorFacts) -> bool {
    facts.transport
        || facts
            .status_codes
            .iter()
            .any(|code| TRANSIENT_STATUS_CODES.contains(code))
        || facts.type_names.iter().any(|name| {
            let lower = name.to_lowercase();
            lower.contains("ratelimit") || lower.contains("servererror")
        })
}

/// Retry a transient call up to `attempts` total tries. The retry observer receives the failed
/// attempt number and error; no sleeping is built in so hosts/tests control backoff
/// deterministically (upstream sleeps `0.1 * attempt` seconds).
pub fn retry_transient<T, E>(
    label: &str,
    attempts: u32,
    mut call: impl FnMut() -> Result<T, E>,
    transient: impl Fn(&E) -> bool,
    mut on_retry: impl FnMut(&str, u32, u32, &E),
) -> Result<T, E> {
    let attempts = attempts.max(1);
    let mut attempt = 1;
    loop {
        match call() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt >= attempts || !transient(&error) {
                    return Err(error);
                }
                on_retry(label, attempt, attempts, &error);
                attempt += 1;
            }
        }
    }
}

/// Build a Vercel backend over an injected runner (real SDK adapter or test fake).
pub fn backend(config: VercelConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    let runtime = config.runtime.trim();
    let spec = SandboxPrepare {
        backend: "vercel_sandbox",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: (!runtime.is_empty()).then(|| runtime.to_owned()),
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: config.disk_mb,
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    SandboxBackend::new(
        "vercel_sandbox",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        snapshots,
        SnapshotStyle::Vercel,
    )
    .with_spec(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_and_image_rules_match_upstream() {
        assert!(is_supported_runtime(""));
        assert!(is_supported_runtime("  "));
        assert!(is_supported_runtime("node24"));
        assert!(is_supported_runtime("python3.13"));
        assert!(!is_supported_runtime("node20"));
        let mut config = VercelConfig::default();
        assert_eq!(create_kwargs(&config), (None, Some(DEFAULT_IMAGE.into())));
        config.runtime = "node22".into();
        assert_eq!(create_kwargs(&config), (Some("node22".into()), None));
        assert_eq!(config.cwd, "/vercel/sandbox");
    }

    #[test]
    fn transient_classification_matches_upstream_statuses_and_names() {
        for code in TRANSIENT_STATUS_CODES {
            assert!(
                is_transient_error(&ErrorFacts {
                    status_codes: vec![code],
                    ..ErrorFacts::default()
                }),
                "{code}"
            );
        }
        assert!(!is_transient_error(&ErrorFacts {
            status_codes: vec![400],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            type_names: vec!["RateLimitError".into()],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            type_names: vec!["Inner".into(), "ServerError".into()],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            transport: true,
            ..ErrorFacts::default()
        }));
        assert!(!is_transient_error(&ErrorFacts {
            type_names: vec!["ValueError".into()],
            status_codes: vec![422],
            transport: false,
        }));
    }

    #[test]
    fn retry_transient_retries_only_transient_failures_deterministically() {
        let mut calls = 0;
        let mut retries = Vec::new();
        let result = retry_transient(
            "sandbox create",
            3,
            || {
                calls += 1;
                if calls < 3 {
                    Err(ErrorFacts {
                        status_codes: vec![503],
                        ..ErrorFacts::default()
                    })
                } else {
                    Ok("created")
                }
            },
            is_transient_error,
            |label, attempt, attempts, _| {
                retries.push((label.to_owned(), attempt, attempts));
            },
        );
        assert_eq!(result, Ok("created"));
        assert_eq!(calls, 3);
        assert_eq!(
            retries,
            vec![
                ("sandbox create".to_owned(), 1, 3),
                ("sandbox create".to_owned(), 2, 3)
            ]
        );

        let mut broken_calls = 0;
        let result = retry_transient(
            "sandbox create",
            3,
            || -> Result<&str, ErrorFacts> {
                broken_calls += 1;
                Err(ErrorFacts {
                    status_codes: vec![400],
                    ..ErrorFacts::default()
                })
            },
            is_transient_error,
            |_, _, _, _| panic!("non-transient errors must not retry"),
        );
        assert_eq!(broken_calls, 1);
        assert!(result.is_err());

        // Exhausted transient retries stop at the attempt cap.
        let mut exhausted = 0;
        let result = retry_transient(
            "sandbox create",
            2,
            || -> Result<&str, ErrorFacts> {
                exhausted += 1;
                Err(ErrorFacts {
                    transport: true,
                    ..ErrorFacts::default()
                })
            },
            is_transient_error,
            |_, _, _, _| {},
        );
        assert_eq!(exhausted, 2);
        assert!(result.is_err());
    }

    type RunCommandCall = (String, String, Vec<String>, String);
    type WriteCall = (String, String, Vec<u8>, Option<u32>);

    #[derive(Default)]
    struct FakeVercelSdk {
        create_failures: Mutex<std::collections::VecDeque<VercelSdkError>>,
        creates: Mutex<Vec<VercelCreateRequest>>,
        sandbox_cwd: Mutex<Option<String>>,
        status: Mutex<String>,
        waits: Mutex<Vec<(String, u64)>>,
        run_commands: Mutex<Vec<RunCommandCall>>,
        home_output: Mutex<String>,
        writes: Mutex<Vec<WriteCall>>,
        write_failures: Mutex<std::collections::VecDeque<VercelSdkError>>,
        snapshot_id: Mutex<Option<String>>,
        stops: Mutex<Vec<String>>,
    }

    impl VercelSdk for FakeVercelSdk {
        fn create(&self, request: &VercelCreateRequest) -> Result<String, VercelSdkError> {
            self.creates.lock().unwrap().push(request.clone());
            let mut failures = self.create_failures.lock().unwrap();
            if let Some(error) = failures.pop_front() {
                return Err(error);
            }
            Ok("sandbox-1".to_owned())
        }

        fn sandbox_cwd(&self, _sandbox_id: &str) -> Result<Option<String>, VercelSdkError> {
            Ok(self.sandbox_cwd.lock().unwrap().clone())
        }

        fn status(&self, _sandbox_id: &str) -> Result<String, VercelSdkError> {
            Ok(self.status.lock().unwrap().clone())
        }

        fn wait_running(&self, sandbox_id: &str, timeout_secs: u64) -> Result<(), VercelSdkError> {
            self.waits
                .lock()
                .unwrap()
                .push((sandbox_id.to_owned(), timeout_secs));
            Ok(())
        }

        fn run_command(
            &self,
            sandbox_id: &str,
            program: &str,
            args: &[String],
            cwd: &str,
        ) -> Result<VercelCommandResult, VercelSdkError> {
            if program == "sh"
                && args
                    .iter()
                    .any(|arg| arg.contains("printf %s \\\"$HOME\\\""))
            {
                return Ok(VercelCommandResult {
                    output: self.home_output.lock().unwrap().clone(),
                    exit_code: 0,
                });
            }
            if program == "sh" && args.iter().any(|arg| arg.contains("$HOME")) {
                return Ok(VercelCommandResult {
                    output: self.home_output.lock().unwrap().clone(),
                    exit_code: 0,
                });
            }
            self.run_commands.lock().unwrap().push((
                sandbox_id.to_owned(),
                program.to_owned(),
                args.to_vec(),
                cwd.to_owned(),
            ));
            Ok(VercelCommandResult {
                output: "ran".to_owned(),
                exit_code: 0,
            })
        }

        fn write_file(
            &self,
            sandbox_id: &str,
            path: &str,
            content: &[u8],
            mode: Option<u32>,
        ) -> Result<(), VercelSdkError> {
            let mut failures = self.write_failures.lock().unwrap();
            if let Some(error) = failures.pop_front() {
                return Err(error);
            }
            self.writes.lock().unwrap().push((
                sandbox_id.to_owned(),
                path.to_owned(),
                content.to_vec(),
                mode,
            ));
            Ok(())
        }

        fn snapshot(&self, _sandbox_id: &str) -> Result<Option<String>, VercelSdkError> {
            Ok(self.snapshot_id.lock().unwrap().clone())
        }

        fn stop(&self, sandbox_id: &str) -> Result<(), VercelSdkError> {
            self.stops.lock().unwrap().push(sandbox_id.to_owned());
            Ok(())
        }
    }

    fn vercel_spec() -> SandboxPrepare {
        SandboxPrepare {
            backend: "vercel_sandbox",
            task_id: "task".to_owned(),
            cwd: "~".to_owned(),
            image: DEFAULT_IMAGE.to_owned(),
            runtime: None,
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: DEFAULT_DISK_MB,
            persistent: true,
            restore_snapshot: None,
        }
    }

    #[test]
    fn vercel_adapter_shapes_create_restore_and_waits_for_running() {
        assert!(verify_vercel_disk(0).is_ok());
        assert!(verify_vercel_disk(DEFAULT_DISK_MB).is_ok());
        assert!(
            verify_vercel_disk(1024)
                .unwrap_err()
                .contains("container_disk")
        );

        let sdk = Arc::new(FakeVercelSdk {
            status: Mutex::new("pending".to_owned()),
            sandbox_cwd: Mutex::new(Some("/vercel/sandbox".to_owned())),
            home_output: Mutex::new("/srv/vercel\n".to_owned()),
            ..FakeVercelSdk::default()
        });
        let runner = VercelSdkRunner::new(sdk.clone());
        let mut spec = vercel_spec();
        spec.runtime = Some("node22".to_owned());
        runner.prepare(&spec).unwrap();
        assert_eq!(runner.sandbox_id().as_deref(), Some("sandbox-1"));
        assert_eq!(runner.resolved_cwd(), "/srv/vercel");
        assert_eq!(runner.remote_home().as_deref(), Some("/srv/vercel"));
        {
            let creates = sdk.creates.lock().unwrap();
            assert_eq!(creates.len(), 1);
            assert_eq!(creates[0].runtime.as_deref(), Some("node22"));
            assert!(creates[0].image.is_none());
            assert!(creates[0].snapshot_id.is_none());
            assert_eq!(creates[0].timeout_secs, 300);
        }
        assert_eq!(
            sdk.waits.lock().unwrap().as_slice(),
            &[("sandbox-1".to_owned(), RUNNING_WAIT_TIMEOUT_SECS)]
        );

        // Snapshot restore drops runtime and image; terminal status fails closed.
        let mut restore = vercel_spec();
        restore.restore_snapshot = Some("snap-9".to_owned());
        restore.runtime = Some("node22".to_owned());
        *sdk.status.lock().unwrap() = "running".to_owned();
        runner.prepare(&restore).unwrap();
        {
            let creates = sdk.creates.lock().unwrap();
            let last = creates.last().unwrap();
            assert_eq!(last.snapshot_id.as_deref(), Some("snap-9"));
            assert!(last.runtime.is_none());
            assert!(last.image.is_none());
        }
        let terminal_sdk = Arc::new(FakeVercelSdk {
            status: Mutex::new("STOPPED".to_owned()),
            ..FakeVercelSdk::default()
        });
        let terminal_runner = VercelSdkRunner::new(terminal_sdk);
        let error = terminal_runner.prepare(&vercel_spec()).unwrap_err();
        assert!(
            error.to_string().contains("terminal state: STOPPED"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn vercel_adapter_retries_transient_create_and_stages_stdin() {
        let transient_facts = ErrorFacts {
            status_codes: vec![503],
            ..ErrorFacts::default()
        };
        let sdk = Arc::new(FakeVercelSdk {
            status: Mutex::new("running".to_owned()),
            sandbox_cwd: Mutex::new(Some(DEFAULT_CWD.to_owned())),
            home_output: Mutex::new(DEFAULT_CWD.to_owned()),
            create_failures: Mutex::new(
                vec![
                    VercelSdkError::transient("503", transient_facts.clone()),
                    VercelSdkError::transient(
                        "transport",
                        ErrorFacts {
                            transport: true,
                            ..ErrorFacts::default()
                        },
                    ),
                ]
                .into(),
            ),
            write_failures: Mutex::new(
                vec![VercelSdkError::transient(
                    "429",
                    ErrorFacts {
                        status_codes: vec![429],
                        ..ErrorFacts::default()
                    },
                )]
                .into(),
            ),
            snapshot_id: Mutex::new(Some("snap-new".to_owned())),
            ..FakeVercelSdk::default()
        });
        let runner = VercelSdkRunner::new(sdk.clone());
        runner.prepare(&vercel_spec()).unwrap();
        assert_eq!(sdk.creates.lock().unwrap().len(), 3);
        assert_eq!(runner.sandbox_id().as_deref(), Some("sandbox-1"));

        let request = RemoteRequest {
            command: "cat".to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            timeout: 30,
            login: true,
            env: vec![("A".to_owned(), "one two".to_owned())],
            stdin_data: Some("stdin-payload".to_owned()),
        };
        let output = runner.execute(&request).await.unwrap();
        assert_eq!(output.output, "ran");
        assert_eq!(output.exit_code, 0);
        // One failed write retried, then the staged file is written mode 0600.
        let staged_path = {
            let writes = sdk.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, "sandbox-1");
            assert!(writes[0].1.starts_with("/tmp/.hermes-stdin-"));
            assert_eq!(writes[0].2, b"stdin-payload");
            assert_eq!(writes[0].3, Some(0o600));
            writes[0].1.clone()
        };
        {
            let commands = sdk.run_commands.lock().unwrap();
            let (sandbox, program, args, cwd) = commands.last().unwrap();
            assert_eq!(sandbox, "sandbox-1");
            assert_eq!(program, "bash");
            assert_eq!(cwd, DEFAULT_CWD);
            assert_eq!(args[0], "-lc");
            assert!(args[1].contains("exec 0< "), "{}", args[1]);
            assert!(args[1].contains(&staged_path));
            assert!(args[1].contains("export A='one two'"));
            assert!(args[1].contains("cat"));
        }
        assert_eq!(
            runner.snapshot("task").await.unwrap().as_deref(),
            Some("snap-new")
        );
        runner.stop(true).await.unwrap();
        assert_eq!(*sdk.stops.lock().unwrap(), vec!["sandbox-1".to_owned()]);
        assert!(runner.sandbox_id().is_none());
        assert!(resolve_vercel_paths(Some("/vercel/sandbox"), "", None).1 == DEFAULT_CWD);
    }
}
