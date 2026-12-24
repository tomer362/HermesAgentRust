//! Git subprocess helpers for the shared filesystem checkpoint store.
//!
//! Every call isolates the store from the host's git configuration (`GIT_CONFIG_GLOBAL`,
//! `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`) so signing hooks or credential helpers cannot
//! break background snapshots, and redirects git at the bare store with `GIT_DIR`,
//! `GIT_WORK_TREE` and a per-project `GIT_INDEX_FILE`.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The result of one git invocation.
#[derive(Debug, Default)]
pub(crate) struct GitOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl GitOutput {
    pub fn stdout_bytes(&self) -> &[u8] {
        &self.stdout
    }

    /// Trimmed UTF-8 stdout (the text-mode contract most git commands use).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }

    pub fn raw_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// `os.devnull` equivalent for git config isolation.
fn devnull() -> &'static OsStr {
    if cfg!(windows) {
        OsStr::new("NUL")
    } else {
        OsStr::new("/dev/null")
    }
}

/// Build a git command with the store's environment. `working_dir` selects the shadow
/// work tree; when absent (store initialization) only config isolation is applied.
fn strip_verbatim(path: &Path) -> std::path::PathBuf {
    let path = path.to_path_buf();
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(stripped);
        }
    }
    path
}

pub(crate) fn command(
    git: &str,
    args: &[&str],
    store: &Path,
    working_dir: Option<&Path>,
    index_file: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> Command {
    let mut command = Command::new(git);
    command.args(args);
    command.env("GIT_CONFIG_GLOBAL", devnull());
    command.env("GIT_CONFIG_SYSTEM", devnull());
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    if let Some(working_dir) = working_dir {
        command.env("GIT_DIR", strip_verbatim(store));
        command.env("GIT_WORK_TREE", strip_verbatim(working_dir));
        command.current_dir(strip_verbatim(working_dir));
        if let Some(index_file) = index_file {
            command.env("GIT_INDEX_FILE", strip_verbatim(index_file));
        }
    } else {
        let store = strip_verbatim(store);
        command.current_dir(store.parent().unwrap_or(&store));
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command
}

/// Run git with a bounded wait, draining both output pipes concurrently so a large diff cannot
/// deadlock against the timeout loop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_input(
    git: &str,
    args: &[&str],
    store: &Path,
    working_dir: Option<&Path>,
    index_file: Option<&Path>,
    extra_env: &[(&str, &str)],
    timeout: Duration,
    input: Option<&[u8]>,
) -> GitOutput {
    if let Some(working_dir) = working_dir
        && !working_dir.is_dir()
    {
        return GitOutput {
            success: false,
            stdout: Vec::new(),
            stderr: format!("working directory not found: {}", working_dir.display()),
        };
    }
    let mut command = command(git, args, store, working_dir, index_file, extra_env);
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return GitOutput {
                success: false,
                stdout: Vec::new(),
                stderr: format!("git is not installed or not on PATH: {error}"),
            };
        }
    };
    if let Some(input) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(input);
    }
    drop(child.stdin.take());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).trim().to_owned()
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    let Some(status) = status else {
        return GitOutput {
            success: false,
            stdout,
            stderr: format!(
                "{} timed out after {}s",
                args.first().copied().unwrap_or("git"),
                timeout.as_secs()
            ),
        };
    };
    GitOutput {
        success: status.success(),
        stdout,
        stderr,
    }
}

pub(crate) fn run(
    git: &str,
    args: &[&str],
    store: &Path,
    working_dir: Option<&Path>,
    index_file: Option<&Path>,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> GitOutput {
    run_with_input(
        git,
        args,
        store,
        working_dir,
        index_file,
        extra_env,
        timeout,
        None,
    )
}
