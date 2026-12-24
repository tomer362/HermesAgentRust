//! Process-tree teardown and parent-death watchdog helpers for session kernels.
//!
//! POSIX kernels lead their own process group and the group is signalled TERM then KILL. Windows
//! has no process groups with the same semantics, so teardown targets the whole tree with
//! `taskkill /PID <pid> /T` (and `/F` for the hard kill). The generated Python runner gains a
//! fail-open Windows parent-process watchdog: it waits on the parent PID through a
//! non-inheritable `SYNCHRONIZE` handle opened with ctypes, never leaks a handle into cell
//! children, and simply disables itself when the handle or platform is unavailable.

use std::sync::Arc;

pub const PARENT_WATCHDOG_ENV: &str = "HERMES_KERNEL_PARENT_PID";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeSignal {
    Term,
    Kill,
}

/// Injectable process-tree signalling seam. Real hosts use [`SystemProcessTree`]; tests use a
/// recording fake to pin teardown ordering without spawning processes.
pub trait ProcessTree: Send + Sync {
    /// Signal `pid`'s whole process tree; returns whether the signal was delivered.
    fn signal(&self, pid: u32, signal: TreeSignal) -> bool;
}

#[derive(Default)]
pub struct SystemProcessTree;

impl ProcessTree for SystemProcessTree {
    fn signal(&self, pid: u32, signal: TreeSignal) -> bool {
        system_signal_tree(pid, signal)
    }
}

pub fn shared_system_tree() -> Arc<dyn ProcessTree> {
    Arc::new(SystemProcessTree)
}

/// `taskkill` argv for Windows process-tree teardown (`/T` includes descendants).
pub fn windows_taskkill_args(pid: u32, signal: TreeSignal) -> Vec<String> {
    let mut args = vec!["/PID".to_owned(), pid.to_string(), "/T".to_owned()];
    if signal == TreeSignal::Kill {
        args.push("/F".to_owned());
    }
    args
}

/// Windows parent-death watchdog env entry. Only Windows gets it, and only for a positive PID.
pub fn parent_watchdog_env(is_windows: bool, parent_pid: u32) -> Option<(&'static str, String)> {
    (is_windows && parent_pid > 0).then(|| (PARENT_WATCHDOG_ENV, parent_pid.to_string()))
}

/// Python source inserted at the top of the generated local kernel runner source.
pub const WATCHDOG_PYTHON_SOURCE: &str = r#"
def _start_parent_process_watchdog():
    """Exit when the Windows parent process exits (fail open when unavailable).

    The watchdog opens a non-inheritable SYNCHRONIZE handle by PID, so cell code cannot leak or
    reuse the handle. A missing/invalid PID, a non-Windows host, or an OpenProcess failure simply
    disables the watchdog; it never kills an otherwise healthy kernel.
    """
    raw_pid = _PARENT_PROCESS_PID
    if sys.platform != "win32" or not raw_pid:
        return
    try:
        import ctypes
        from ctypes import wintypes

        pid = int(raw_pid)
        if pid <= 0:
            return
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        kernel32.WaitForSingleObject.restype = wintypes.DWORD
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.restype = wintypes.BOOL
        handle = kernel32.OpenProcess(0x00100000, False, pid)
        if not handle:
            return
    except (ImportError, OSError, TypeError, ValueError):
        return

    def _wait():
        try:
            result = kernel32.WaitForSingleObject(handle, 0xFFFFFFFF)
        finally:
            kernel32.CloseHandle(handle)
        if result == 0x00000000:
            os._exit(0)

    threading.Thread(target=_wait, name="hermes-parent-watchdog", daemon=True).start()


_start_parent_process_watchdog()
"#;

#[cfg(unix)]
fn system_signal_tree(pid: u32, signal: TreeSignal) -> bool {
    if pid == 0 {
        return false;
    }
    let mapped = match signal {
        TreeSignal::Term => crate::Signal::Term,
        TreeSignal::Kill => crate::Signal::Kill,
    };
    crate::local::signal_group(pid, mapped);
    true
}

#[cfg(windows)]
fn system_signal_tree(pid: u32, signal: TreeSignal) -> bool {
    if pid == 0 {
        return false;
    }
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("taskkill")
        .args(windows_taskkill_args(pid, signal))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(any(unix, windows)))]
fn system_signal_tree(_pid: u32, _signal: TreeSignal) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingTree {
        signals: Mutex<Vec<(u32, TreeSignal)>>,
    }

    impl ProcessTree for RecordingTree {
        fn signal(&self, pid: u32, signal: TreeSignal) -> bool {
            self.signals.lock().unwrap().push((pid, signal));
            true
        }
    }

    #[test]
    fn windows_taskkill_arguments_cover_the_tree_and_hard_kill() {
        assert_eq!(
            windows_taskkill_args(4242, TreeSignal::Term),
            vec!["/PID", "4242", "/T"]
        );
        assert_eq!(
            windows_taskkill_args(4242, TreeSignal::Kill),
            vec!["/PID", "4242", "/T", "/F"]
        );
    }

    #[test]
    fn watchdog_env_is_windows_only_and_fails_open_for_invalid_pid() {
        assert_eq!(
            parent_watchdog_env(true, 1234),
            Some((PARENT_WATCHDOG_ENV, "1234".to_owned()))
        );
        assert_eq!(parent_watchdog_env(false, 1234), None);
        assert_eq!(parent_watchdog_env(true, 0), None);
    }

    #[test]
    fn watchdog_source_is_guarded_pops_env_and_never_inherits_handle() {
        assert!(WATCHDOG_PYTHON_SOURCE.contains("sys.platform != \"win32\""));
        assert!(WATCHDOG_PYTHON_SOURCE.contains("if not handle:"));
        assert!(WATCHDOG_PYTHON_SOURCE.contains("OpenProcess(0x00100000, False, pid)"));
        assert!(
            WATCHDOG_PYTHON_SOURCE
                .contains("except (ImportError, OSError, TypeError, ValueError):")
        );
        assert!(WATCHDOG_PYTHON_SOURCE.contains("os._exit(0)"));
        assert!(WATCHDOG_PYTHON_SOURCE.contains("_PARENT_PROCESS_PID"));
        assert!(!WATCHDOG_PYTHON_SOURCE.contains("SetHandleInformation"));
    }

    #[test]
    fn fake_process_tree_records_term_then_kill_escalation() {
        let tree = RecordingTree {
            signals: Mutex::new(Vec::new()),
        };
        assert!(tree.signal(900, TreeSignal::Term));
        assert!(tree.signal(900, TreeSignal::Kill));
        assert_eq!(
            *tree.signals.lock().unwrap(),
            vec![(900, TreeSignal::Term), (900, TreeSignal::Kill)]
        );
    }
}
