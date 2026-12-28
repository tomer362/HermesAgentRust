//! The `local` backend (upstream `terminal_backends/local.py`): one process group per command,
//! killed on timeout, cancellation, or when a pipe holder outlives the shell.

use std::io;

use async_trait::async_trait;

use crate::backend::{CommandSpec, ExecBackend, RawOutcome, Signal, Spawned};

pub struct LocalBackend;

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::other("the terminal tool is only supported on Unix platforms in this port")
}

#[async_trait]
impl ExecBackend for LocalBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    #[cfg(unix)]
    async fn run(&self, spec: &CommandSpec) -> io::Result<RawOutcome> {
        unix::run(spec).await
    }

    #[cfg(not(unix))]
    async fn run(&self, _spec: &CommandSpec) -> io::Result<RawOutcome> {
        Err(unsupported())
    }

    #[cfg(unix)]
    fn spawn(&self, spec: &CommandSpec) -> io::Result<Spawned> {
        unix::spawn(spec)
    }

    #[cfg(not(unix))]
    fn spawn(&self, _spec: &CommandSpec) -> io::Result<Spawned> {
        Err(unsupported())
    }

    #[cfg(unix)]
    fn signal(&self, pid: u32, signal: Signal) {
        unix::signal_group(pid, signal);
    }

    #[cfg(not(unix))]
    fn signal(&self, _pid: u32, _signal: Signal) {}
}

#[cfg(unix)]
pub(crate) use unix::signal_group;

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    use super::{CommandSpec, RawOutcome, Signal, Spawned};
    use crate::capture::Collector;

    /// Kills the whole process group when dropped, so a cancelled call leaves no children.
    struct GroupKill(Option<u32>);

    impl GroupKill {
        fn kill(&self) {
            if let Some(pid) = self.0 {
                signal_group(pid, Signal::Kill);
            }
        }
    }

    impl Drop for GroupKill {
        fn drop(&mut self) {
            self.kill();
        }
    }

    pub fn signal_group(pid: u32, signal: Signal) {
        if let Some(pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let signal = match signal {
                Signal::Term => rustix::process::Signal::TERM,
                Signal::Kill => rustix::process::Signal::KILL,
            };
            let _ = rustix::process::kill_process_group(pid, signal);
        }
    }

    fn shell() -> &'static str {
        if Path::new("/bin/bash").exists() {
            "/bin/bash"
        } else {
            "/bin/sh"
        }
    }

    fn command(spec: &CommandSpec) -> Command {
        let mut command = Command::new(shell());
        if spec.login {
            command.arg("-l");
        }
        command
            .arg("-c")
            .arg(&spec.command)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .stdin(if spec.stdin_data.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        command
    }

    pub fn exit_code(status: std::process::ExitStatus) -> i64 {
        status
            .code()
            .map(i64::from)
            .or_else(|| status.signal().map(|signal| -i64::from(signal)))
            .unwrap_or(-1)
    }

    pub fn spawn(spec: &CommandSpec) -> io::Result<Spawned> {
        if spec.pty {
            match crate::pty::spawn(spec) {
                Ok(spawned) => return Ok(spawned),
                Err(error) => {
                    let mut fallback = spawn_pipe(spec)?;
                    fallback.pty_fallback = Some(format!("the PTY spawn failed ({error})"));
                    return Ok(fallback);
                }
            }
        }
        spawn_pipe(spec)
    }

    fn spawn_pipe(spec: &CommandSpec) -> io::Result<Spawned> {
        let mut command = command(spec);
        let mut file_log = None;
        if let Some(log) = spec.output_log.as_ref() {
            let file = crate::registry_output::open_output_log(log)?;
            let stderr = file.try_clone()?;
            command.stdout(Stdio::from(file));
            command.stderr(Stdio::from(stderr));
            file_log = Some(log);
        }
        let _ = file_log;
        let mut child = command.spawn()?;
        let pid = child.id().unwrap_or(0);
        let stdout = child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        let stderr = child
            .stderr
            .take()
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        Ok(Spawned {
            pid,
            stdout,
            stderr,
            control: None,
            pty: false,
            pty_fallback: None,
            exit: Box::pin(async move {
                match child.wait().await {
                    Ok(status) => Ok(exit_code(status)),
                    Err(_) => Ok(-1),
                }
            }),
        })
    }

    pub async fn run(spec: &CommandSpec) -> io::Result<RawOutcome> {
        let timeout = spec.timeout;
        let mut child = command(spec).spawn()?;
        let group = GroupKill(child.id());
        let writer = match (spec.stdin_data.clone(), child.stdin.take()) {
            (Some(data), Some(mut stdin)) => Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(data.as_bytes()).await;
                let _ = stdin.shutdown().await;
            })),
            _ => None,
        };
        let collector = Arc::new(Mutex::new(Collector::with_spill(spec.spill_path.clone())));
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::spawn(read(stdout, Arc::clone(&collector))));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(tokio::spawn(read(stderr, Arc::clone(&collector))));
        }
        let waited = tokio::time::timeout(Duration::from_secs(timeout), child.wait()).await;
        let (exit, suffix) = match waited {
            Ok(status) => (exit_code(status?), String::new()),
            Err(_) => {
                group.kill();
                let _ = child.wait().await;
                (124, format!("\n[Command timed out after {timeout}s]"))
            }
        };
        // The shell exited; let the pipes drain, then kill any group member still holding them.
        let drained = tokio::time::timeout(Duration::from_millis(500), async {
            for reader in &mut readers {
                let _ = reader.await;
            }
        })
        .await;
        if drained.is_err() {
            group.kill();
            tokio::time::sleep(Duration::from_millis(50)).await;
            for reader in &readers {
                reader.abort();
            }
        }
        if let Some(writer) = writer {
            let _ = writer.await;
        }
        let mut collector = collector
            .lock()
            .map_err(|_| io::Error::other("output collector poisoned"))?;
        let (output, dropped_chars) = collector.render(&suffix);
        let output_total_chars = collector.total_chars();
        let full_output_path = collector.take_spill();
        drop(collector);
        // Leave a clean group behind only when pipes closed normally: the group id may be reused.
        let mut group = group;
        if drained.is_ok() {
            group.0 = None;
        }
        Ok(RawOutcome {
            output,
            exit_code: exit,
            dropped_chars,
            full_output_path,
            output_total_chars,
        })
    }

    async fn read<R: tokio::io::AsyncRead + Unpin>(
        mut stream: R,
        collector: Arc<Mutex<Collector>>,
    ) {
        let mut buffer = vec![0u8; 8192];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if let Ok(mut collector) = collector.lock() {
                        collector.push(&buffer[..count]);
                    }
                }
            }
        }
    }
}
