//! Remote sandbox execution for `execute_code` (upstream `tools/code_execution_tool.py` remote
//! paths, `tools/code_execution_rpc.py` file-RPC poller, `tools/code_kernel_remote.py`).
//!
//! The backend drives an injectable [`SandboxRunner`] (the same seam the cloud terminal
//! backends use) with run-to-completion commands, matching upstream's `env.execute()` contract.
//! It prefers the owner's detached remote session kernel (file cell protocol) and fails open to
//! per-call script shipping when a kernel cannot be spawned. Tool RPC uses the generated
//! `hermes_tools.py` file transport plus the host poller below; tokens travel only in an env
//! file shipped over stdin, never in command arguments. Remote writes are owner-only and atomic
//! where they publish files.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};

use crate::backend::Signal;
use crate::remote::{RemoteOutput, RemoteRequest, SandboxRunner};
use crate::shell_state::shell_quote;

use super::{
    CellOutcome, CellStatus, CodeExecutionBackend, CodeRequest, KernelMetadata, LogEntry, RpcState,
    ToolBridge, ToolError, generate_hermes_tools_module_with_transport, handle_rpc_line,
    remote_kernel_runner_source, rpc_token_ok, stale_module_names,
};

const MAX_STDOUT_BYTES_REMOTE_CAPTURE: usize = super::MAX_STDOUT_BYTES;
const CANCEL_SENTINEL: &str = "__execute_code_cancelled__";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RemoteKernelKey {
    owner: String,
    env_type: String,
    tools: Vec<String>,
}

#[derive(Clone, Debug)]
struct RemoteKernelEntry {
    kernel_dir: String,
    pid: u32,
    pid_str: String,
    rpc_token: String,
    last_used: u64,
    execution_count: u64,
    cell_seq: u64,
    attached: usize,
}

/// Remote sandbox backend over an injectable [`SandboxRunner`].
pub struct RemoteCodeBackend {
    runner: Arc<dyn SandboxRunner>,
    name: &'static str,
    env_type: &'static str,
    temp_dir: String,
    file_rpc_poll: Duration,
    cell_poll: Duration,
    kernels: Mutex<HashMap<RemoteKernelKey, RemoteKernelEntry>>,
    cell_gate: tokio::sync::Mutex<()>,
}

impl RemoteCodeBackend {
    pub fn new(runner: Arc<dyn SandboxRunner>) -> Self {
        Self {
            runner,
            name: "remote",
            env_type: "remote",
            temp_dir: "/tmp".to_owned(),
            file_rpc_poll: Duration::from_millis(100),
            cell_poll: Duration::from_millis(500),
            kernels: Mutex::new(HashMap::new()),
            cell_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_name(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }

    pub fn with_env_type(mut self, env_type: &'static str) -> Self {
        self.env_type = env_type;
        self
    }

    pub fn with_temp_dir(mut self, temp_dir: impl Into<String>) -> Self {
        self.temp_dir = temp_dir.into();
        self
    }

    pub fn with_poll_intervals(mut self, file_rpc: Duration, cell: Duration) -> Self {
        self.file_rpc_poll = file_rpc;
        self.cell_poll = cell;
        self
    }

    /// Number of live remote kernel records (tests/diagnostics).
    pub fn remote_kernel_count(&self) -> usize {
        self.kernels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    async fn execute_cmd(
        &self,
        command: &str,
        timeout: u64,
        stdin_data: Option<String>,
    ) -> Result<RemoteOutput, String> {
        self.runner
            .execute(&RemoteRequest {
                command: command.to_owned(),
                cwd: "/".to_owned(),
                timeout,
                login: false,
                env: Vec::new(),
                stdin_data,
            })
            .await
            .map_err(|error| format!("remote sandbox command failed: {error}"))
    }

    async fn execute_checked(
        &self,
        command: &str,
        what: &str,
        timeout: u64,
        stdin_data: Option<String>,
    ) -> Result<RemoteOutput, String> {
        let result = self.execute_cmd(command, timeout, stdin_data).await?;
        if result.exit_code != 0 {
            return Err(format!("{what} failed: {:?}", result.output));
        }
        Ok(result)
    }

    async fn remote_write(
        &self,
        remote_path: &str,
        content: &str,
        atomic: bool,
        timeout: u64,
        check: bool,
    ) -> Result<RemoteOutput, String> {
        remote_write_with(
            self.runner.as_ref(),
            remote_path,
            content,
            atomic,
            timeout,
            check,
        )
        .await
    }

    async fn ship_env_file_and_launch(
        &self,
        remote_dir: &str,
        env_name: &str,
        launch: &str,
        rpc_dir: &str,
        rpc_token: &str,
        extra_env: &[(&str, &str)],
    ) -> Result<String, String> {
        let mut values: Vec<(&str, &str)> = vec![
            ("HERMES_RPC_DIR", rpc_dir),
            ("HERMES_RPC_TOKEN", rpc_token),
            ("PYTHONDONTWRITEBYTECODE", "1"),
        ];
        values.extend(extra_env.iter().copied());
        let tz = timezone_name();
        if let Some(tz) = tz.as_deref() {
            values.push(("TZ", tz));
        }
        let lines = env_file_content(&values);
        self.remote_write(&format!("{remote_dir}/{env_name}"), &lines, false, 30, true)
            .await?;
        Ok(format!(
            "( cd {} && set -a && . ./{} && set +a && {} )",
            shell_quote(remote_dir),
            env_name,
            launch
        ))
    }

    async fn kernel_alive(&self, pid: &str) -> bool {
        self.execute_cmd(
            &format!("kill -0 {} 2>/dev/null && echo ALIVE", shell_quote(pid)),
            15,
            None,
        )
        .await
        .is_ok_and(|output| output.output.contains("ALIVE"))
    }

    async fn kill_remote_kernel(&self, kernel: &RemoteKernelEntry) {
        let q_pid = shell_quote(&kernel.pid_str);
        let _ = self
            .execute_cmd(
                &format!("pkill -TERM -P {q_pid} 2>/dev/null; kill {q_pid} 2>/dev/null; true"),
                15,
                None,
            )
            .await;
        let _ = self
            .execute_cmd(
                &format!("rm -rf {}", shell_quote(&kernel.kernel_dir)),
                15,
                None,
            )
            .await;
    }

    fn signal_kernels_now(&self, kernels: Vec<RemoteKernelEntry>) {
        for kernel in kernels {
            if kernel.pid != 0 {
                self.runner.signal(kernel.pid, Signal::Kill);
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let runner = Arc::clone(&self.runner);
                let command = format!(
                    "pkill -TERM -P {} 2>/dev/null; kill {} 2>/dev/null; rm -rf {}",
                    shell_quote(&kernel.pid_str),
                    shell_quote(&kernel.pid_str),
                    shell_quote(&kernel.kernel_dir)
                );
                handle.spawn(async move {
                    let _ = runner
                        .execute(&RemoteRequest {
                            command,
                            cwd: "/".to_owned(),
                            timeout: 15,
                            login: false,
                            env: Vec::new(),
                            stdin_data: None,
                        })
                        .await;
                });
            }
        }
    }

    async fn spawn_remote_kernel(
        &self,
        _owner: &str,
        sandbox_tools: &BTreeSet<String>,
        idle_exit: u64,
    ) -> Option<RemoteKernelEntry> {
        let temp_dir = effective_temp_dir(&self.temp_dir);
        let simple = uuid::Uuid::new_v4().simple().to_string();
        let kernel_dir = format!("{temp_dir}/hermes_rkernel_{}", &simple[..12]);
        let cells = format!("{kernel_dir}/cells");
        let rpc = format!("{kernel_dir}/rpc");
        let setup = private_dirs_command(&kernel_dir, &[cells.clone(), rpc.clone()]);
        if self
            .execute_checked(&setup, "remote kernel dir setup", 15, None)
            .await
            .is_err()
        {
            return None;
        }
        let rpc_token = new_token();
        let runner_source = remote_kernel_runner_source(MAX_STDOUT_BYTES_REMOTE_CAPTURE, idle_exit);
        if self
            .remote_write(
                &format!("{kernel_dir}/kernel_runner.py"),
                &runner_source,
                false,
                30,
                true,
            )
            .await
            .is_err()
        {
            let _ = self
                .execute_cmd(&format!("rm -rf {}", shell_quote(&kernel_dir)), 15, None)
                .await;
            return None;
        }
        let tools_source =
            generate_hermes_tools_module_with_transport(sandbox_tools, super::RpcTransport::File);
        if self
            .remote_write(
                &format!("{kernel_dir}/hermes_tools.py"),
                &tools_source,
                false,
                30,
                true,
            )
            .await
            .is_err()
        {
            let _ = self
                .execute_cmd(&format!("rm -rf {}", shell_quote(&kernel_dir)), 15, None)
                .await;
            return None;
        }
        let launch = "rm -f ./kernel.env && touch runner.log && chmod 600 runner.log && { nohup python3 kernel_runner.py > runner.log 2>&1 & echo \"PID:$!\"; }";
        let launch_cmd = match self
            .ship_env_file_and_launch(
                &kernel_dir,
                "kernel.env",
                launch,
                &rpc,
                &rpc_token,
                &[
                    ("HERMES_KERNEL_DIR", &kernel_dir),
                    ("PYTHONPATH", &kernel_dir),
                ],
            )
            .await
        {
            Ok(command) => command,
            Err(_) => {
                let _ = self
                    .execute_cmd(&format!("rm -rf {}", shell_quote(&kernel_dir)), 15, None)
                    .await;
                return None;
            }
        };
        let started = self.execute_cmd(&launch_cmd, 20, None).await.ok()?;
        let pid_str = started
            .output
            .lines()
            .filter_map(|line| line.trim().strip_prefix("PID:"))
            .map(str::trim)
            .find(|pid| !pid.is_empty() && pid.chars().all(|ch| ch.is_ascii_digit()))
            .map(str::to_owned);
        let Some(pid_str) = pid_str else {
            let _ = self
                .execute_cmd(&format!("rm -rf {}", shell_quote(&kernel_dir)), 15, None)
                .await;
            return None;
        };
        let pid = pid_str.parse::<u32>().unwrap_or(0);
        if !self.kernel_alive(&pid_str).await {
            let _ = self
                .execute_cmd(&format!("rm -rf {}", shell_quote(&kernel_dir)), 15, None)
                .await;
            return None;
        }
        Some(RemoteKernelEntry {
            kernel_dir,
            pid,
            pid_str,
            rpc_token,
            last_used: now_millis(),
            execution_count: 0,
            cell_seq: 0,
            attached: 0,
        })
    }

    async fn run_remote_cell(
        &self,
        kernel_dir: &str,
        seq: &str,
        timeout: u64,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> (String, Value) {
        let q_cells = shell_quote(&format!("{kernel_dir}/cells"));
        let q_res = shell_quote(&format!("cell_res_{seq}.json"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
        loop {
            if cancel.is_some_and(|token| token.is_cancelled()) {
                return ("interrupted".to_owned(), json!({}));
            }
            let body = self
                .execute_cmd(&format!("cat {q_cells}/{q_res} 2>/dev/null"), 20, None)
                .await
                .ok()
                .map(|output| output.output)
                .unwrap_or_default();
            let body = body.trim();
            if !body.is_empty() {
                let (payload, status) = match serde_json::from_str::<Value>(body) {
                    Ok(payload) => {
                        let status = payload
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("error")
                            .to_owned();
                        (payload, status)
                    }
                    Err(_) => (json!({}), "protocol-error".to_owned()),
                };
                let _ = self
                    .execute_cmd(&format!("rm -f {q_cells}/{q_res}"), 10, None)
                    .await;
                return (status, payload);
            }
            if tokio::time::Instant::now() >= deadline {
                return ("timeout".to_owned(), json!({}));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let step = if self.cell_poll.is_zero() {
                Duration::ZERO
            } else {
                self.cell_poll.min(remaining)
            };
            if step.is_zero() {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(step).await;
            }
        }
    }

    async fn execute_in_remote_kernel(
        &self,
        request: &CodeRequest<'_>,
    ) -> Result<Option<CellOutcome>, String> {
        let key = RemoteKernelKey {
            owner: request.owner.to_owned(),
            env_type: self.env_type.to_owned(),
            tools: request.sandbox_tools.iter().cloned().collect(),
        };
        let now = now_millis();
        let expired: Vec<RemoteKernelEntry> = {
            let mut kernels = self
                .kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired_keys: Vec<RemoteKernelKey> = kernels
                .iter()
                .filter(|(candidate, entry)| {
                    **candidate != key
                        && entry.attached == 0
                        && now.saturating_sub(entry.last_used)
                            > request.kernel_idle_timeout.saturating_mul(1000)
                })
                .map(|(candidate, _)| candidate.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|candidate| kernels.remove(&candidate))
                .collect()
        };
        for kernel in expired {
            self.kill_remote_kernel(&kernel).await;
        }

        let existing = {
            self.kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .cloned()
        };
        let mut state_reset = false;
        let mut state_lost = false;
        let mut reused = false;
        let mut kernel = if let Some(existing) = existing {
            if request.reset {
                self.remove_kernel_if(&key, &existing.rpc_token);
                self.kill_remote_kernel(&existing).await;
                state_reset = true;
                None
            } else if !self.kernel_alive(&existing.pid_str).await {
                self.remove_kernel_if(&key, &existing.rpc_token);
                self.kill_remote_kernel(&existing).await;
                state_lost = true;
                None
            } else {
                reused = true;
                Some(existing)
            }
        } else {
            None
        };

        if kernel.is_none() {
            let Some(spawned) = self
                .spawn_remote_kernel(
                    request.owner,
                    request.sandbox_tools,
                    request.kernel_idle_timeout,
                )
                .await
            else {
                return Ok(None);
            };
            let mut evicted = Vec::new();
            {
                let mut kernels = self
                    .kernels
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                kernels.insert(key.clone(), spawned.clone());
                let cap = request.max_session_kernels.max(1);
                while kernels.len() > cap {
                    let candidate = kernels
                        .iter()
                        .filter(|(candidate, entry)| **candidate != key && entry.attached == 0)
                        .map(|(candidate, entry)| (entry.last_used, candidate.clone()))
                        .min_by_key(|(stamp, _)| *stamp)
                        .map(|(_, candidate)| candidate);
                    let Some(candidate) = candidate else {
                        break;
                    };
                    if let Some(entry) = kernels.remove(&candidate) {
                        evicted.push(entry);
                    }
                }
            }
            for entry in evicted {
                self.kill_remote_kernel(&entry).await;
            }
            kernel = Some(spawned);
        }
        let mut kernel = kernel.expect("kernel present");
        kernel.cell_seq += 1;
        let seq = format!("{:06}", kernel.cell_seq);
        {
            let mut kernels = self
                .kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = kernels.get_mut(&key) {
                entry.cell_seq = kernel.cell_seq;
                entry.last_used = now_millis();
                entry.attached += 1;
            } else {
                kernels.insert(key.clone(), kernel.clone());
                if let Some(entry) = kernels.get_mut(&key) {
                    entry.attached += 1;
                }
            }
        }
        let request_path = format!("{}/cells/cell_req_{seq}.json", kernel.kernel_dir);
        let payload_text = json!({"id": seq, "code": request.code}).to_string();
        if let Err(error) = self
            .remote_write(&request_path, &payload_text, true, 30, true)
            .await
        {
            self.remove_kernel_if(&key, &kernel.rpc_token);
            let _ = self.kernels.lock().map(|mut kernels| {
                if let Some(entry) = kernels.get_mut(&key) {
                    entry.attached = entry.attached.saturating_sub(1);
                }
            });
            self.kill_remote_kernel(&kernel).await;
            return Err(error);
        }

        let rpc_dir = format!("{}/rpc", kernel.kernel_dir);
        let rpc_quoted = shell_quote(&rpc_dir);
        let _ = self
            .execute_cmd(
                &format!("rm -f {rpc_quoted}/req_* {rpc_quoted}/res_*"),
                10,
                None,
            )
            .await;
        let mut counter = 0usize;
        let mut log: Vec<LogEntry> = Vec::new();
        let cell_cancel = tokio_util::sync::CancellationToken::new();
        let cell_cancel_after = cell_cancel.clone();
        let kernel_dir = kernel.kernel_dir.clone();
        let seq_for_cell = seq.clone();
        let cell_future = async {
            let result = self
                .run_remote_cell(
                    &kernel_dir,
                    &seq_for_cell,
                    request.timeout,
                    request.cancel.as_ref(),
                )
                .await;
            cell_cancel_after.cancel();
            result
        };
        let poller_future = poll_file_rpc_loop(
            self.runner.as_ref(),
            &rpc_dir,
            &kernel.rpc_token,
            request.sandbox_tools,
            request.max_tool_calls,
            request.bridge,
            &mut counter,
            &mut log,
            &cell_cancel,
            self.file_rpc_poll,
        );
        let ((cell_status, cell_payload), ()) = tokio::join!(cell_future, poller_future);
        let tool_errors: Vec<ToolError> = log
            .iter()
            .filter_map(|entry| {
                entry.error.as_ref().map(|error| ToolError {
                    tool: entry.tool.clone(),
                    error: error.clone(),
                })
            })
            .take(5)
            .collect();

        let mut discard = false;
        let mut ended = false;
        let execution_count = cell_payload
            .get("execution_count")
            .and_then(Value::as_u64)
            .unwrap_or(kernel.execution_count + 1);
        kernel.execution_count = execution_count;
        let mut note = None;
        let mut state_lost_out = state_lost;
        let mut status = CellStatus::Success;
        let mut stdout = cell_payload
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let stderr = cell_payload
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut traceback = cell_payload
            .get("traceback")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut error = None;
        let mut exit_code = 0;
        let stale_modules = stale_module_names(&cell_payload);
        match cell_status.as_str() {
            "timeout" | "protocol-error" | "no-result" | "interrupted" => {
                discard = true;
                state_lost_out = true;
                status = if cell_status == "timeout" {
                    CellStatus::Timeout
                } else if cell_status == "interrupted" {
                    CellStatus::Interrupted
                } else {
                    CellStatus::KernelDied
                };
                exit_code = -1;
                note = Some(match status {
                    CellStatus::Timeout => {
                        "Cell timed out; the remote session kernel was killed and its state was lost. The next call starts a fresh kernel.".to_owned()
                    }
                    CellStatus::Interrupted => "Interrupted; the remote session kernel was killed and its state was lost.".to_owned(),
                    _ => "Remote kernel protocol failure; kernel killed, state lost.".to_owned(),
                });
                error = Some(match status {
                    CellStatus::Timeout => format!(
                        "Cell timed out after {}s; the remote session kernel was killed and its state was lost. The next call starts a fresh kernel.",
                        request.timeout
                    ),
                    CellStatus::Interrupted => {
                        "Interrupted; the session kernel was killed and its state was lost."
                            .to_owned()
                    }
                    _ => "The remote session kernel died while running the cell.".to_owned(),
                });
                stdout = String::new();
                traceback = String::new();
            }
            "exit" => {
                discard = true;
                ended = true;
            }
            "ok" | "success" => {}
            "error" => {
                status = CellStatus::Error;
                exit_code = 1;
                error = Some(
                    traceback
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or("Cell raised an exception.")
                        .to_owned(),
                );
            }
            _ => {
                discard = true;
                status = CellStatus::KernelDied;
                exit_code = -1;
                error = Some("The remote session kernel died while running the cell.".to_owned());
            }
        }
        if state_lost && note.is_none() {
            note = Some(
                "The previous remote kernel was gone (transport drop, container restart, or idle self-exit); state from earlier calls was lost and a fresh kernel was started."
                    .to_owned(),
            );
        }
        let metadata = KernelMetadata {
            mode: "remote",
            reused,
            execution_count,
            state_reset,
            ended,
            remote: true,
            state_lost: state_lost_out,
            note,
        };
        let outcome = CellOutcome {
            status,
            stdout,
            stderr,
            traceback,
            error,
            exit_code,
            tool_calls_made: counter,
            tool_errors,
            kernel: Some(metadata),
            stale_modules,
            stdout_spill_text: None,
            interrupt_reason: (status == CellStatus::Interrupted)
                .then(|| request.interrupt_reason.map(str::to_owned))
                .flatten(),
        };

        {
            let mut kernels = self
                .kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if discard {
                if kernels
                    .get(&key)
                    .is_some_and(|entry| entry.rpc_token == kernel.rpc_token)
                {
                    kernels.remove(&key);
                }
            } else if let Some(entry) = kernels.get_mut(&key)
                && entry.rpc_token == kernel.rpc_token
            {
                entry.execution_count = kernel.execution_count;
                entry.cell_seq = kernel.cell_seq;
                entry.last_used = now_millis();
                entry.attached = entry.attached.saturating_sub(1);
            }
        }
        if discard {
            self.kill_remote_kernel(&kernel).await;
        }
        Ok(Some(outcome))
    }

    fn remove_kernel_if(&self, key: &RemoteKernelKey, token: &str) {
        let mut kernels = self
            .kernels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if kernels
            .get(key)
            .is_some_and(|entry| entry.rpc_token == token)
        {
            kernels.remove(key);
        }
    }

    async fn run_remote_per_call(&self, request: &CodeRequest<'_>) -> Result<CellOutcome, String> {
        let temp_dir = effective_temp_dir(&self.temp_dir);
        let simple = uuid::Uuid::new_v4().simple().to_string();
        let sandbox_dir = format!("{temp_dir}/hermes_exec_{}", &simple[..12]);
        let rpc_dir = format!("{sandbox_dir}/rpc");
        let cleanup = format!("rm -rf {}", shell_quote(&sandbox_dir));
        let result = self
            .run_per_call_inner(request, &sandbox_dir, &rpc_dir)
            .await;
        let _ = self.execute_cmd(&cleanup, 15, None).await;
        result
    }

    async fn run_per_call_inner(
        &self,
        request: &CodeRequest<'_>,
        sandbox_dir: &str,
        rpc_dir: &str,
    ) -> Result<CellOutcome, String> {
        let setup = private_dirs_command(sandbox_dir, &[rpc_dir.to_owned()]);
        self.execute_checked(&setup, "remote sandbox setup", 10, None)
            .await?;
        let rpc_token = new_token();
        let tools_source = generate_hermes_tools_module_with_transport(
            request.sandbox_tools,
            super::RpcTransport::File,
        );
        self.remote_write(
            &format!("{sandbox_dir}/hermes_tools.py"),
            &tools_source,
            false,
            30,
            true,
        )
        .await?;
        self.remote_write(
            &format!("{sandbox_dir}/script.py"),
            request.code,
            false,
            30,
            true,
        )
        .await?;
        let launch_cmd = self
            .ship_env_file_and_launch(
                sandbox_dir,
                "sandbox.env",
                "exec python3 script.py",
                rpc_dir,
                &rpc_token,
                &[],
            )
            .await?;
        let rpc_cancel = tokio_util::sync::CancellationToken::new();
        let cancel_after = rpc_cancel.clone();
        let mut counter = 0usize;
        let mut log: Vec<LogEntry> = Vec::new();
        let launch = self.execute_cmd(&launch_cmd, request.timeout.max(1), None);
        let poller = poll_file_rpc_loop(
            self.runner.as_ref(),
            rpc_dir,
            &rpc_token,
            request.sandbox_tools,
            request.max_tool_calls,
            request.bridge,
            &mut counter,
            &mut log,
            &rpc_cancel,
            self.file_rpc_poll,
        );
        let launch_result = tokio::join!(
            async {
                let result = tokio::select! {
                    result = launch => result,
                    _ = wait_cancelled(request.cancel.as_ref()) => Err(CANCEL_SENTINEL.to_owned()),
                };
                cancel_after.cancel();
                result
            },
            poller
        )
        .0;
        let tool_errors: Vec<ToolError> = log
            .iter()
            .filter_map(|entry| {
                entry.error.as_ref().map(|error| ToolError {
                    tool: entry.tool.clone(),
                    error: error.clone(),
                })
            })
            .take(5)
            .collect();
        match launch_result {
            Err(error) if error == CANCEL_SENTINEL => Ok(CellOutcome {
                status: CellStatus::Interrupted,
                stdout: String::new(),
                stderr: String::new(),
                traceback: String::new(),
                error: Some(
                    "Interrupted; the session kernel was killed and its state was lost.".to_owned(),
                ),
                exit_code: -1,
                tool_calls_made: counter,
                tool_errors,
                kernel: None,
                stale_modules: Vec::new(),
                stdout_spill_text: None,
                interrupt_reason: request.interrupt_reason.map(str::to_owned),
            }),
            Err(error) => Err(error),
            Ok(output) => {
                let exit_code = output.exit_code;
                let status = match exit_code {
                    124 => CellStatus::Timeout,
                    130 => CellStatus::Interrupted,
                    0 => CellStatus::Success,
                    _ => CellStatus::Error,
                };
                let error = match status {
                    CellStatus::Timeout => Some(format!(
                        "Script timed out after {}s and was killed.",
                        request.timeout
                    )),
                    CellStatus::Error => Some(format!("Script exited with code {exit_code}")),
                    _ => None,
                };
                Ok(CellOutcome {
                    status,
                    stdout: output.output,
                    stderr: String::new(),
                    traceback: String::new(),
                    error,
                    exit_code,
                    tool_calls_made: counter,
                    tool_errors,
                    kernel: None,
                    stale_modules: Vec::new(),
                    stdout_spill_text: None,
                    interrupt_reason: (status == CellStatus::Interrupted)
                        .then(|| request.interrupt_reason.map(str::to_owned))
                        .flatten(),
                })
            }
        }
    }
}

#[async_trait]
impl CodeExecutionBackend for RemoteCodeBackend {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn execute(&self, request: CodeRequest<'_>) -> Result<CellOutcome, String> {
        let _gate = self.cell_gate.lock().await;
        if request
            .cancel
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Ok(CellOutcome {
                status: CellStatus::Interrupted,
                stdout: String::new(),
                stderr: String::new(),
                traceback: String::new(),
                error: Some(
                    "Interrupted; the session kernel was killed and its state was lost.".to_owned(),
                ),
                exit_code: -1,
                tool_calls_made: 0,
                tool_errors: Vec::new(),
                kernel: None,
                stale_modules: Vec::new(),
                stdout_spill_text: None,
                interrupt_reason: request.interrupt_reason.map(str::to_owned),
            });
        }
        let check = self
            .execute_cmd("command -v python3 >/dev/null 2>&1 && echo OK", 15, None)
            .await?;
        if !check.output.contains("OK") {
            return Err(format!(
                "Python 3 is not available in the {} terminal environment. Install Python to use execute_code with remote backends.",
                self.env_type
            ));
        }
        match self.execute_in_remote_kernel(&request).await {
            Ok(Some(outcome)) => return Ok(outcome),
            Ok(None) => {}
            Err(_) => {
                // Spawn/protocol failure fails open to the per-call path.
            }
        }
        self.run_remote_per_call(&request).await
    }

    fn reset_owner(&self, owner: &str) {
        let removed: Vec<RemoteKernelEntry> = {
            let mut kernels = self
                .kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys: Vec<RemoteKernelKey> = kernels
                .keys()
                .filter(|key| key.owner == owner)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| kernels.remove(&key))
                .collect()
        };
        self.signal_kernels_now(removed);
    }

    fn shutdown(&self) {
        let removed: Vec<RemoteKernelEntry> = {
            let mut kernels = self
                .kernels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *kernels).into_values().collect()
        };
        self.signal_kernels_now(removed);
    }
}

impl Drop for RemoteCodeBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

static LAST_STAMP: AtomicU64 = AtomicU64::new(0);

/// Strictly monotonic millisecond-like stamp so rapid sequential kernels have a deterministic
/// LRU order even when wall time does not advance between calls.
fn now_millis() -> u64 {
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64);
    let mut previous = LAST_STAMP.load(Ordering::Relaxed);
    loop {
        let next = wall.max(previous.saturating_add(1));
        match LAST_STAMP.compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return next,
            Err(actual) => previous = actual,
        }
    }
}

fn timezone_name() -> Option<String> {
    std::env::var("HERMES_TIMEZONE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("TZ")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

pub(crate) fn effective_temp_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        let trimmed = trimmed.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        "/tmp".to_owned()
    }
}

/// Owner-only directory creation command (`umask 077 && mkdir -p ... && chmod 700 ...`).
pub fn private_dirs_command(root: &str, subdirs: &[String]) -> String {
    let mkdir_dirs: Vec<String> = if subdirs.is_empty() {
        vec![shell_quote(root)]
    } else {
        subdirs.iter().map(|dir| shell_quote(dir)).collect()
    };
    let chmod_dirs: Vec<String> = std::iter::once(root.to_owned())
        .chain(subdirs.iter().cloned())
        .map(|dir| shell_quote(&dir))
        .collect();
    format!(
        "umask 077 && mkdir -p {} && chmod 700 {}",
        mkdir_dirs.join(" "),
        chmod_dirs.join(" ")
    )
}

/// `KEY='quoted value'` lines shipped as the remote env file (never on argv).
pub(crate) fn env_file_content(values: &[(&str, &str)]) -> String {
    let mut content = String::new();
    for (key, value) in values {
        content.push_str(key);
        content.push('=');
        content.push_str(&shell_quote(value));
        content.push('\n');
    }
    content
}

async fn wait_cancelled(cancel: Option<&tokio_util::sync::CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

async fn remote_write_with(
    runner: &dyn SandboxRunner,
    remote_path: &str,
    content: &str,
    atomic: bool,
    timeout: u64,
    check: bool,
) -> Result<RemoteOutput, String> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
    let target = shell_quote(remote_path);
    let write = if atomic {
        format!("base64 -d > {target}.tmp && mv -f {target}.tmp {target}")
    } else {
        format!("base64 -d > {target}")
    };
    let command = format!("umask 077 && {write}");
    let result = runner
        .execute(&RemoteRequest {
            command,
            cwd: "/".to_owned(),
            timeout,
            login: false,
            env: Vec::new(),
            stdin_data: Some(encoded),
        })
        .await
        .map_err(|error| format!("remote sandbox command failed: {error}"))?;
    if check && result.exit_code != 0 {
        return Err(format!(
            "remote file ship for {remote_path:?} failed: {:?}",
            result.output
        ));
    }
    Ok(result)
}

async fn remove_remote_request(runner: &dyn SandboxRunner, request_file: &str) {
    let _ = runner
        .execute(&RemoteRequest {
            command: format!("rm -f {}", shell_quote(request_file)),
            cwd: "/".to_owned(),
            timeout: 5,
            login: false,
            env: Vec::new(),
            stdin_data: None,
        })
        .await;
}

/// One deterministic remote file-RPC poll pass: list request files, authenticate, enforce the
/// allow-list/budget via the shared RPC pipeline, publish an owner-only atomic response, and
/// delete the request. Malformed/unauthorized/malformed-seq requests are removed silently.
#[allow(clippy::too_many_arguments)]
pub async fn poll_file_rpc_once(
    runner: &dyn SandboxRunner,
    rpc_dir: &str,
    rpc_token: &str,
    allowed_tools: &BTreeSet<String>,
    max_tool_calls: usize,
    bridge: &dyn ToolBridge,
    tool_call_counter: &mut usize,
    tool_call_log: &mut Vec<LogEntry>,
) -> Result<(), String> {
    let q_dir = shell_quote(rpc_dir);
    let listing = runner
        .execute(&RemoteRequest {
            command: format!("ls -1 {q_dir}/req_* 2>/dev/null || true"),
            cwd: "/".to_owned(),
            timeout: 10,
            login: false,
            env: Vec::new(),
            stdin_data: None,
        })
        .await
        .map_err(|error| format!("remote RPC listing failed: {error}"))?;
    let mut request_files: Vec<String> = listing
        .output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(".tmp") && line.contains("/req_"))
        .map(str::to_owned)
        .collect();
    request_files.sort();
    for request_file in request_files {
        let read = runner
            .execute(&RemoteRequest {
                command: format!("cat {}", shell_quote(&request_file)),
                cwd: "/".to_owned(),
                timeout: 10,
                login: false,
                env: Vec::new(),
                stdin_data: None,
            })
            .await;
        let Ok(read) = read else {
            continue;
        };
        let body = read.output.trim();
        let Ok(request) = serde_json::from_str::<Value>(body) else {
            remove_remote_request(runner, &request_file).await;
            continue;
        };
        if !rpc_token_ok(&request, rpc_token) {
            remove_remote_request(runner, &request_file).await;
            continue;
        }
        let Some(seq) = request
            .get("seq")
            .and_then(Value::as_i64)
            .filter(|seq| *seq >= 0)
        else {
            remove_remote_request(runner, &request_file).await;
            continue;
        };
        let mut state = RpcState {
            token: rpc_token,
            allowed: allowed_tools,
            max_tool_calls,
            counter: tool_call_counter,
            log: tool_call_log,
            bridge,
        };
        let result = handle_rpc_line(body, &mut state).await;
        let result_path = format!("{rpc_dir}/res_{seq:06}");
        remote_write_with(runner, &result_path, &result, true, 60, false).await?;
        remove_remote_request(runner, &request_file).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn poll_file_rpc_loop(
    runner: &dyn SandboxRunner,
    rpc_dir: &str,
    rpc_token: &str,
    allowed_tools: &BTreeSet<String>,
    max_tool_calls: usize,
    bridge: &dyn ToolBridge,
    tool_call_counter: &mut usize,
    tool_call_log: &mut Vec<LogEntry>,
    cancel: &tokio_util::sync::CancellationToken,
    interval: Duration,
) {
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let _ = poll_file_rpc_once(
            runner,
            rpc_dir,
            rpc_token,
            allowed_tools,
            max_tool_calls,
            bridge,
            tool_call_counter,
            tool_call_log,
        )
        .await;
        if cancel.is_cancelled() {
            break;
        }
        if interval.is_zero() {
            tokio::task::yield_now().await;
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::TERMINAL_BLOCKED_PARAMS;
    use crate::remote::RemoteRequest;
    use hermes_config::code_execution::ExecutionMode;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Handler = Box<dyn Fn(&str) -> RemoteOutput + Send + Sync>;

    struct ScriptedRunner {
        handlers: Mutex<Vec<(String, Handler)>>,
        requests: Mutex<Vec<RemoteRequest>>,
        signals: Mutex<Vec<(u32, Signal)>>,
    }

    impl ScriptedRunner {
        fn new(handlers: Vec<(&str, Handler)>) -> Self {
            Self {
                handlers: Mutex::new(
                    handlers
                        .into_iter()
                        .map(|(needle, handler)| (needle.to_owned(), handler))
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
                signals: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<RemoteRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn signals(&self) -> Vec<(u32, Signal)> {
            self.signals.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SandboxRunner for ScriptedRunner {
        async fn execute(&self, request: &RemoteRequest) -> std::io::Result<RemoteOutput> {
            self.requests.lock().unwrap().push(request.clone());
            let handlers = self.handlers.lock().unwrap();
            for (needle, handler) in handlers.iter() {
                if request.command.contains(needle) {
                    return Ok(handler(&request.command));
                }
            }
            Ok(RemoteOutput {
                output: String::new(),
                exit_code: 0,
            })
        }

        fn signal(&self, pid: u32, signal: Signal) {
            self.signals.lock().unwrap().push((pid, signal));
        }
    }

    fn output(text: &str, exit_code: i64) -> RemoteOutput {
        RemoteOutput {
            output: text.to_owned(),
            exit_code,
        }
    }

    struct StaticBridge {
        result: String,
        seen: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ToolBridge for StaticBridge {
        async fn dispatch(&self, tool: &str, args: Value) -> String {
            self.seen.lock().unwrap().push((tool.to_owned(), args));
            self.result.clone()
        }
    }

    fn request<'a>(
        owner: &'a str,
        code: &'a str,
        enabled: &'a BTreeSet<String>,
        bridge: &'a dyn ToolBridge,
        timeout: u64,
    ) -> CodeRequest<'a> {
        CodeRequest {
            owner,
            code,
            mode: ExecutionMode::Strict,
            sandbox_tools: enabled,
            timeout,
            max_tool_calls: 5,
            max_session_kernels: 4,
            kernel_idle_timeout: 1800,
            reset: false,
            bridge,
            cancel: None,
            interrupt_reason: None,
            env_passthrough: std::collections::BTreeMap::new(),
            env_unset: std::collections::BTreeSet::new(),
        }
    }

    fn tools(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn cell_payload(status: &str, stdout: &str, execution_count: u64) -> Value {
        json!({
            "id": "000001",
            "status": status,
            "stdout": stdout,
            "stderr": "",
            "stdout_clipped": false,
            "stderr_clipped": false,
            "traceback": "",
            "execution_count": execution_count,
            "stale_modules": [],
        })
    }

    fn spawn_ok_handlers(cells: Vec<Value>) -> Vec<(&'static str, Handler)> {
        let queue = Arc::new(Mutex::new(VecDeque::from(cells)));
        let pid_counter = Arc::new(AtomicUsize::new(4241));
        let pid_counter2 = Arc::clone(&pid_counter);
        vec![
            ("command -v python3", Box::new(|_| output("OK\n", 0))),
            (
                "nohup",
                Box::new(move |_| {
                    let pid = pid_counter2.fetch_add(1, Ordering::Relaxed) + 1;
                    output(&format!("PID:{pid}\n"), 0)
                }),
            ),
            ("kill -0", Box::new(|_| output("ALIVE\n", 0))),
            (
                "cat ",
                Box::new(move |_| {
                    let next = queue.lock().unwrap().pop_front();
                    match next {
                        Some(payload) => output(&payload.to_string(), 0),
                        None => output("", 0),
                    }
                }),
            ),
        ]
    }

    #[test]
    fn private_dirs_and_env_file_quote_values() {
        let command =
            private_dirs_command("/tmp/hermes exec", &["/tmp/hermes exec/rpc".to_owned()]);
        assert!(command.starts_with("umask 077 && mkdir -p "));
        assert!(command.contains("'/tmp/hermes exec'"));
        assert!(command.contains("chmod 700"));
        let env = env_file_content(&[
            ("HERMES_RPC_TOKEN", "secret-token"),
            ("TZ", "US/Eastern; echo PWNED"),
        ]);
        assert!(env.contains("HERMES_RPC_TOKEN=secret-token\n"));
        assert!(env.contains("TZ='US/Eastern; echo PWNED'\n"));
        assert!(!env.contains("TZ=US/Eastern; echo PWNED"));
        assert_eq!(effective_temp_dir("/data/tmp/"), "/data/tmp");
        assert_eq!(effective_temp_dir("relative"), "/tmp");
        assert_eq!(effective_temp_dir("/"), "/");
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_command_creates_owner_only_directories_under_real_shell() {
        if !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("exchange").to_string_lossy().into_owned();
        let rpc = format!("{root}/rpc");
        let command = private_dirs_command(&root, std::slice::from_ref(&rpc));
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &command])
            .status()
            .unwrap();
        assert!(status.success());
        use std::os::unix::fs::PermissionsExt;
        for dir in [&root, &rpc] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{dir}");
        }
    }

    #[tokio::test]
    async fn file_rpc_poll_once_enforces_auth_grant_budget_and_blocks_background_params() {
        let rpc_dir = "/tmp/hermes_rpc";
        let token = "right-token";
        let valid_terminal = json!({
            "seq": 3,
            "token": token,
            "tool": "terminal",
            "args": {
                "command": "echo ok",
                "background": true,
                "pty": true,
                "notify": true,
                "notify_on_complete": true,
                "watch_patterns": ["x"],
                "heartbeat": 60,
                "persist_on_release": true,
                "timeout": 3,
            },
        });
        let over_budget = json!({
            "seq": 4,
            "token": token,
            "tool": "terminal",
            "args": {"command": "echo over"},
        });
        let runner = ScriptedRunner::new(vec![
            (
                "ls -1",
                Box::new(|_| {
                    output(
                        "/tmp/hermes_rpc/req_000001\n/tmp/hermes_rpc/req_000002\n/tmp/hermes_rpc/req_000003\n/tmp/hermes_rpc/req_000004\n/tmp/hermes_rpc/req_000005\n/tmp/hermes_rpc/req_000006.tmp\n",
                        0,
                    )
                }),
            ),
            (
                "cat /tmp/hermes_rpc/req_000001",
                Box::new(|_| {
                    output(
                        &json!({"seq": 1, "tool": "terminal", "args": {}}).to_string(),
                        0,
                    )
                }),
            ),
            (
                "cat /tmp/hermes_rpc/req_000002",
                Box::new(|_| {
                    output(
                        &json!({"seq": 2, "token": "wrong", "tool": "terminal", "args": {}})
                            .to_string(),
                        0,
                    )
                }),
            ),
            (
                "cat /tmp/hermes_rpc/req_000003",
                Box::new(move |_| output(&valid_terminal.to_string(), 0)),
            ),
            (
                "cat /tmp/hermes_rpc/req_000004",
                Box::new(move |_| output(&over_budget.to_string(), 0)),
            ),
            (
                "cat /tmp/hermes_rpc/req_000005",
                Box::new(|_| {
                    output(&json!({"seq": "bad", "token": "right-token", "tool": "terminal", "args": {}}).to_string(), 0)
                }),
            ),
        ]);
        let bridge = StaticBridge {
            result: json!({"output": "ok", "exit_code": 0}).to_string(),
            seen: Mutex::default(),
        };
        let allowed = tools(&["terminal"]);
        let mut counter = 0usize;
        let mut log: Vec<LogEntry> = Vec::new();
        poll_file_rpc_once(
            &runner,
            rpc_dir,
            token,
            &allowed,
            1,
            &bridge,
            &mut counter,
            &mut log,
        )
        .await
        .unwrap();
        assert_eq!(counter, 1);
        assert_eq!(log.len(), 1);
        {
            let seen = bridge.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].0, "terminal");
            let args = seen[0].1.as_object().unwrap();
            for blocked in TERMINAL_BLOCKED_PARAMS {
                assert!(!args.contains_key(*blocked), "{blocked}");
            }
            assert_eq!(args["command"], "echo ok");
        }
        let commands: Vec<String> = runner.requests().into_iter().map(|r| r.command).collect();
        // Unauthorized/malformed requests get no response and are removed.
        assert!(!commands.iter().any(|cmd| cmd.contains("res_000001")));
        assert!(!commands.iter().any(|cmd| cmd.contains("res_000002")));
        assert!(!commands.iter().any(|cmd| cmd.contains("res_000005")));
        assert!(
            commands
                .iter()
                .any(|cmd| cmd.contains("rm -f /tmp/hermes_rpc/req_000001"))
        );
        assert!(
            commands
                .iter()
                .any(|cmd| cmd.contains("rm -f /tmp/hermes_rpc/req_000002"))
        );
        assert!(
            commands
                .iter()
                .any(|cmd| cmd.contains("rm -f /tmp/hermes_rpc/req_000005"))
        );
        // Valid request gets an atomic owner-only response; over-budget request gets a budget error.
        assert!(commands.iter().any(|cmd| {
            cmd.contains("umask 077 && base64 -d > /tmp/hermes_rpc/res_000003.tmp && mv -f /tmp/hermes_rpc/res_000003.tmp /tmp/hermes_rpc/res_000003")
        }));
        assert!(commands.iter().any(|cmd| cmd.contains("res_000004")));
        let requests = runner.requests();
        let res4 = requests
            .iter()
            .find(|r| r.command.contains("res_000004.tmp"))
            .unwrap();
        let decoded = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(res4.stdin_data.as_ref().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert!(decoded.contains("Tool call limit reached (1)"), "{decoded}");
        // The terminal request body never appears in argv.
        assert!(!commands.iter().any(|cmd| cmd.contains(token)));
    }

    #[tokio::test]
    async fn remote_per_call_ships_private_files_hides_token_and_maps_exit_modes() {
        let runner = Arc::new(ScriptedRunner::new(vec![
            ("command -v python3", Box::new(|_| output("OK\n", 0))),
            ("python3 script.py", Box::new(|_| output("hello\n", 0))),
        ]));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_temp_dir("/data/data/com.termux/files/usr/tmp")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&["terminal"]);
        let outcome = backend
            .execute(request("owner", "print('hello')", &enabled, &bridge, 30))
            .await
            .unwrap();
        assert_eq!(outcome.status, CellStatus::Success, "{outcome:?}");
        assert!(outcome.stdout.contains("hello"));
        assert!(outcome.kernel.is_none());
        let requests = runner.requests();
        let commands: Vec<&str> = requests.iter().map(|r| r.command.as_str()).collect();
        assert!(commands.iter().any(|cmd| {
            cmd.contains("mkdir -p /data/data/com.termux/files/usr/tmp/hermes_exec_")
        }));
        assert!(
            commands
                .iter()
                .any(|cmd| cmd.contains("rm -rf /data/data/com.termux/files/usr/tmp/hermes_exec_"))
        );
        assert!(
            !commands
                .iter()
                .any(|cmd| cmd.contains("mkdir -p /tmp/hermes_exec_"))
        );
        assert!(commands.iter().any(|cmd| cmd.contains(". ./sandbox.env")));
        // The RPC token travels only in the base64 stdin payload of env/tool ships.
        let ships: Vec<&RemoteRequest> = requests
            .iter()
            .filter(|r| r.command.contains("base64 -d"))
            .collect();
        assert!(ships.len() >= 3);
        let mut decoded_payloads = Vec::new();
        for ship in &ships {
            let decoded = String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(ship.stdin_data.as_ref().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert!(!commands.iter().any(|cmd| cmd.contains(&decoded)));
            decoded_payloads.push(decoded);
        }
        assert!(
            decoded_payloads
                .iter()
                .any(|body| body.contains("HERMES_RPC_TOKEN="))
        );
        assert!(
            decoded_payloads
                .iter()
                .any(|body| body.contains("HERMES_RPC_DIR="))
        );
        let token_line = decoded_payloads
            .iter()
            .flat_map(|body| body.lines())
            .find_map(|line| line.strip_prefix("HERMES_RPC_TOKEN="))
            .unwrap();
        let token_value = token_line.trim_matches('\'');
        assert!(!token_value.is_empty());
        assert!(!commands.iter().any(|cmd| cmd.contains(token_value)));
        // Timeout/interrupted/non-zero exit mapping.
        for (exit, expected, expected_error) in [
            (
                124i64,
                CellStatus::Timeout,
                Some("Script timed out after 5s and was killed."),
            ),
            (130, CellStatus::Interrupted, None),
            (7, CellStatus::Error, Some("Script exited with code 7")),
        ] {
            let runner = Arc::new(ScriptedRunner::new(vec![
                ("command -v python3", Box::new(|_| output("OK\n", 0))),
                (
                    "python3 script.py",
                    Box::new(move |_| output("partial\n", exit)),
                ),
            ]));
            let backend = RemoteCodeBackend::new(runner)
                .with_env_type("ssh")
                .with_poll_intervals(Duration::ZERO, Duration::ZERO);
            let outcome = backend
                .execute(request("owner", "print(1)", &enabled, &bridge, 5))
                .await
                .unwrap();
            assert_eq!(outcome.status, expected, "{exit}: {outcome:?}");
            assert_eq!(outcome.exit_code, exit);
            assert_eq!(outcome.error.as_deref(), expected_error);
        }
    }

    #[tokio::test]
    async fn remote_per_call_cleans_up_on_python_missing_and_reports_error() {
        let runner = Arc::new(ScriptedRunner::new(vec![(
            "command -v python3",
            Box::new(|_| output("", 1)),
        )]));
        let backend = RemoteCodeBackend::new(runner)
            .with_env_type("docker")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&[]);
        let error = backend
            .execute(request("owner", "print(1)", &enabled, &bridge, 5))
            .await
            .unwrap_err();
        assert!(
            error.contains("Python 3 is not available in the docker terminal environment"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn remote_kernel_spawns_reuses_resets_and_respawns_after_death() {
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let live_probe = Arc::clone(&live);
        let mut handlers = spawn_ok_handlers(vec![
            cell_payload("ok", "one\n", 1),
            cell_payload("ok", "two\n", 2),
            cell_payload("ok", "three\n", 3),
            cell_payload("ok", "four\n", 4),
        ]);
        handlers.retain(|(needle, _)| *needle != "kill -0");
        handlers.push((
            "kill -0",
            Box::new(move |_| {
                if live_probe.load(Ordering::Relaxed) {
                    output("ALIVE\n", 0)
                } else {
                    output("", 1)
                }
            }),
        ));
        let runner = Arc::new(ScriptedRunner::new(handlers));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&["read_file"]);
        let first = backend
            .execute(request("owner", "print('one')", &enabled, &bridge, 10))
            .await
            .unwrap();
        assert_eq!(first.status, CellStatus::Success, "{first:?}");
        let meta = first.kernel.as_ref().unwrap();
        assert!(meta.remote && !meta.reused);
        assert_eq!(meta.execution_count, 1);
        assert!(first.stdout.contains("one"));
        assert_eq!(backend.remote_kernel_count(), 1);

        let second = backend
            .execute(request("owner", "print('two')", &enabled, &bridge, 10))
            .await
            .unwrap();
        let meta = second.kernel.as_ref().unwrap();
        assert!(meta.remote && meta.reused);
        assert_eq!(meta.execution_count, 2);
        assert!(second.stdout.contains("two"));
        let spawns = |runner: &ScriptedRunner| {
            runner
                .requests()
                .into_iter()
                .filter(|request| request.command.contains("nohup python3 kernel_runner.py"))
                .count()
        };
        assert_eq!(spawns(&runner), 1);

        let mut reset = request("owner", "print('three')", &enabled, &bridge, 10);
        reset.reset = true;
        let third = backend.execute(reset).await.unwrap();
        let meta = third.kernel.as_ref().unwrap();
        assert!(!meta.reused && meta.state_reset);
        assert!(third.stdout.contains("three"));
        assert_eq!(spawns(&runner), 2);

        // Mark the kernel dead; the next call reports state loss and starts fresh.
        live.store(false, Ordering::Relaxed);
        let mut handlers = spawn_ok_handlers(vec![cell_payload("ok", "four\n", 1)]);
        handlers.retain(|(needle, _)| *needle != "kill -0");
        // The existing kernel's liveness probe fails first; the respawn's own probe succeeds.
        let probes = Arc::new(AtomicUsize::new(0));
        let probes_clone = Arc::clone(&probes);
        handlers.push((
            "kill -0",
            Box::new(move |_| {
                let count = probes_clone.fetch_add(1, Ordering::Relaxed);
                if count == 0 {
                    output("", 1)
                } else {
                    output("ALIVE\n", 0)
                }
            }),
        ));
        runner.handlers.lock().unwrap().clear();
        runner.handlers.lock().unwrap().extend(
            handlers
                .into_iter()
                .map(|(needle, h)| (needle.to_owned(), h)),
        );
        let fourth = backend
            .execute(request("owner", "print('four')", &enabled, &bridge, 10))
            .await
            .unwrap();
        let meta = fourth.kernel.as_ref().unwrap();
        assert!(meta.state_lost, "{fourth:?}");
        assert!(
            meta.note
                .as_deref()
                .unwrap_or("")
                .contains("state from earlier calls was lost"),
            "{fourth:?}"
        );
        assert!(fourth.stdout.contains("four"));
    }

    #[tokio::test]
    async fn remote_kernel_timeout_kills_without_waiting_real_time() {
        let runner = Arc::new(ScriptedRunner::new(vec![
            ("command -v python3", Box::new(|_| output("OK\n", 0))),
            ("nohup", Box::new(|_| output("PID:77\n", 0))),
            ("kill -0", Box::new(|_| output("ALIVE\n", 0))),
            ("cat ", Box::new(|_| output("", 0))),
        ]));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&[]);
        let started = std::time::Instant::now();
        let outcome = backend
            .execute(request("owner", "print(1)", &enabled, &bridge, 0))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(outcome.status, CellStatus::Timeout, "{outcome:?}");
        let meta = outcome.kernel.as_ref().unwrap();
        assert!(meta.state_lost && meta.remote);
        assert!(meta.note.as_deref().unwrap_or("").contains("timed out"));
        assert_eq!(backend.remote_kernel_count(), 0);
        assert!(
            runner
                .requests()
                .iter()
                .any(|request| request.command.contains("kill 77"))
        );
    }

    #[tokio::test]
    async fn remote_kernel_spawn_failure_fails_open_to_per_call() {
        let runner = Arc::new(ScriptedRunner::new(vec![
            ("command -v python3", Box::new(|_| output("OK\n", 0))),
            ("nohup", Box::new(|_| output("sh: cannot fork\n", 1))),
            (
                "python3 script.py",
                Box::new(|_| output("per-call ran\n", 0)),
            ),
        ]));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&["read_file"]);
        let outcome = backend
            .execute(request("owner", "print(1)", &enabled, &bridge, 10))
            .await
            .unwrap();
        assert_eq!(outcome.status, CellStatus::Success, "{outcome:?}");
        assert!(outcome.kernel.is_none());
        assert!(outcome.stdout.contains("per-call ran"));
        assert_eq!(backend.remote_kernel_count(), 0);
        let commands: Vec<String> = runner.requests().into_iter().map(|r| r.command).collect();
        assert!(
            commands
                .iter()
                .any(|cmd| cmd.contains("nohup python3 kernel_runner.py"))
        );
        assert!(commands.iter().any(|cmd| cmd.contains("python3 script.py")));
    }

    #[tokio::test]
    async fn remote_kernel_cap_eviction_tool_set_and_owner_disposal() {
        let cells = (0..12)
            .map(|i| cell_payload("ok", &format!("cell-{i}\n"), i + 1))
            .collect();
        let runner = Arc::new(ScriptedRunner::new(spawn_ok_handlers(cells)));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&["read_file"]);
        for owner in ["owner-0", "owner-1", "owner-2"] {
            let mut req = request(owner, "print(1)", &enabled, &bridge, 10);
            req.max_session_kernels = 2;
            let outcome = backend.execute(req).await.unwrap();
            assert_eq!(outcome.status, CellStatus::Success, "{outcome:?}");
        }
        assert_eq!(backend.remote_kernel_count(), 2);
        // owner-0 was least-recently used and evicted.
        let owners_owned: Vec<String> = backend
            .kernels
            .lock()
            .unwrap()
            .keys()
            .map(|key| key.owner.clone())
            .collect();
        assert!(!owners_owned.contains(&"owner-0".to_owned()));
        assert!(owners_owned.contains(&"owner-1".to_owned()));
        assert!(owners_owned.contains(&"owner-2".to_owned()));

        // A different tool set gets its own kernel.
        let other_tools = tools(&["terminal"]);
        let outcome = backend
            .execute(request("owner-1", "print(1)", &other_tools, &bridge, 10))
            .await
            .unwrap();
        assert_eq!(outcome.status, CellStatus::Success, "{outcome:?}");
        assert_eq!(backend.remote_kernel_count(), 3);

        // Owner disposal removes only that owner's kernels and signals their PIDs.
        backend.reset_owner("owner-1");
        assert_eq!(backend.remote_kernel_count(), 1);
        assert!(!runner.signals().is_empty());
    }

    #[tokio::test]
    async fn remote_kernel_maps_error_stale_modules_and_exit_teardown() {
        let cells = vec![
            json!({
                "id": "000001",
                "status": "error",
                "stdout": "partial\n",
                "stderr": "warn\n",
                "traceback": "Traceback\nValueError: boom\n",
                "execution_count": 1,
                "stale_modules": ["pkg.mod", "bad name", "x;y"],
            }),
            cell_payload("exit", "bye\n", 2),
        ];
        let runner = Arc::new(ScriptedRunner::new(spawn_ok_handlers(cells)));
        let backend = RemoteCodeBackend::new(runner.clone())
            .with_env_type("ssh")
            .with_poll_intervals(Duration::ZERO, Duration::ZERO);
        let bridge = StaticBridge {
            result: "{}".to_owned(),
            seen: Mutex::default(),
        };
        let enabled = tools(&[]);
        let error = backend
            .execute(request("owner", "1/0", &enabled, &bridge, 10))
            .await
            .unwrap();
        assert_eq!(error.status, CellStatus::Error, "{error:?}");
        assert_eq!(error.exit_code, 1);
        assert!(error.traceback.contains("ValueError"));
        assert_eq!(error.error.as_deref(), Some("ValueError: boom"));
        assert_eq!(error.stale_modules, vec!["pkg.mod".to_owned()]);
        let ended = backend
            .execute(request("owner", "sys.exit(0)", &enabled, &bridge, 10))
            .await
            .unwrap();
        let meta = ended.kernel.as_ref().unwrap();
        assert!(meta.ended, "{ended:?}");
        assert_eq!(ended.status, CellStatus::Success);
        assert_eq!(backend.remote_kernel_count(), 0);
    }
}
