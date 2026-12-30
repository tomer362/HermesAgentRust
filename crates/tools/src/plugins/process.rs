//! Process-group helpers shared by plugin subprocess hosts and the bounded package manager.
//!
//! Child processes that execute plugin code or package-manager commands are spawned in their own
//! process group on Unix (`process_group(0)` / `process_group`), so timeout and shutdown cleanup
//! can terminate descendants that outlive the direct child. On Windows a hard kill falls back to
//! `taskkill /T /F` for the child tree.

use std::process::Child;
use std::time::{Duration, Instant};

/// Signal the process group led by `pid`.
///
/// On Unix the child must have been spawned with its own process group (`process_group(0)`) so
/// this can never signal the Hermes process group. `hard = false` sends `SIGTERM`; `hard = true`
/// sends `SIGKILL`. On Windows only the hard kill maps to `taskkill /T /F`.
#[cfg(unix)]
pub fn signal_process_group(pid: u32, hard: bool) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return;
    };
    let signal = if hard {
        rustix::process::Signal::KILL
    } else {
        rustix::process::Signal::TERM
    };
    let _ = rustix::process::kill_process_group(pid, signal);
}

#[cfg(not(unix))]
pub fn signal_process_group(pid: u32, hard: bool) {
    if !hard {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Best-effort bounded termination of a child and its process group: SIGTERM, a short grace
/// period, then SIGKILL. Never blocks longer than `grace` + the final wait.
pub fn terminate_child_tree(child: &mut Child, grace: Duration) {
    let pid = child.id();
    signal_process_group(pid, false);
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                // The direct child exited; make sure no descendant survived in its group.
                signal_process_group(pid, true);
                return;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    signal_process_group(pid, true);
    let _ = child.kill();
    let _ = child.wait();
}

/// Whether a live process exists for `pid` (best-effort; used by cleanup tests/diagnostics).
#[cfg(unix)]
pub fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    rustix::process::test_kill_process(pid).is_ok()
}

#[cfg(not(unix))]
pub fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let mut command = std::process::Command::new("tasklist");
    command.args(["/FI", &format!("PID eq {pid}"), "/NH"]);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    command
        .output()
        .ok()
        .is_some_and(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_reported_alive() {
        assert!(process_exists(std::process::id()));
        assert!(!process_exists(0));
    }
}
