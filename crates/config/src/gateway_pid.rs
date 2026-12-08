//! Gateway pid file: the running gateway's pid and start time under the profile root.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub const PID_FILE: &str = "gateway.pid";

#[derive(Clone, Debug, PartialEq)]
pub struct GatewayPid {
    pub pid: u32,
    pub started_at: Option<String>,
    /// The process start-time fingerprint (Linux `starttime`, `ps lstart` elsewhere). A pid file
    /// without it, or whose fingerprint no longer matches, is stale: a reused pid is not ours.
    pub start_time: Option<String>,
}

pub fn path(root: &Path) -> PathBuf {
    root.join(PID_FILE)
}

/// Write the pid file atomically (best effort for callers that must not fail startup).
pub fn write(root: &Path, pid: u32) -> Result<()> {
    // Never replace the record of a different gateway that is still running.
    if let Some(existing) = read(root)
        && existing.pid != pid
        && alive(&existing)
    {
        anyhow::bail!("gateway already running (pid {})", existing.pid);
    }
    let payload = json!({
        "pid": pid,
        "started_at": chrono::Utc::now().to_rfc3339(),
        "start_time": process_start_time(pid),
    });
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(
        &mut temporary,
        (serde_json::to_string(&payload)? + "\n").as_bytes(),
    )?;
    temporary
        .persist(path(root))
        .context("write gateway pid file")?;
    Ok(())
}

/// Read the pid file; `None` when missing or unparseable.
pub fn read(root: &Path) -> Option<GatewayPid> {
    let text = fs::read_to_string(path(root)).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    let pid = value.get("pid")?.as_u64()?;
    let pid = u32::try_from(pid).ok()?;
    if pid == 0 {
        return None;
    }
    Some(GatewayPid {
        pid,
        started_at: value
            .get("started_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        start_time: value
            .get("start_time")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

pub fn remove(root: &Path) {
    let _ = fs::remove_file(path(root));
}

/// Whether the process is still alive. Linux treats a zombie as dead; other Unix hosts use
/// `kill -0`; Windows uses `tasklist`.
pub fn is_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // The state field follows the parenthesized comm: "123 (sleep) S ...".
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next());
        state.is_some_and(|state| state != 'Z')
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(unix))]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
    }
}

/// The process start-time fingerprint used to tell a live gateway from a reused pid.
fn process_start_time(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after the parenthesized comm: state is index 0, starttime is field 22 (index 19).
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(19).map(str::to_owned)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let output = Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }
    #[cfg(windows)]
    {
        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {pid}).StartTime.ToString('o')"),
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Whether the recorded pid is alive **and** still the process the file was written for.
/// A pid file without a fingerprint is stale by definition (fail closed).
pub fn alive(record: &GatewayPid) -> bool {
    if !is_alive(record.pid) {
        return false;
    }
    let Some(expected) = record.start_time.as_deref() else {
        return false;
    };
    process_start_time(record.pid).as_deref() == Some(expected)
}

/// Ask the recorded process to terminate (SIGTERM / taskkill), after re-verifying its identity.
pub fn terminate(record: &GatewayPid) -> bool {
    if !alive(record) {
        return false;
    }
    let pid = record.pid;
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(unix))]
    {
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn pid_file_round_trips_and_stale_pids_are_removed() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        assert!(read(root).is_none());
        write(root, std::process::id()).unwrap();
        let stored = read(root).unwrap();
        assert_eq!(stored.pid, std::process::id());
        assert!(stored.started_at.is_some());
        assert!(stored.start_time.is_some());
        assert!(is_alive(std::process::id()));
        assert!(alive(&stored));
        let mut tampered = stored.clone();
        tampered.start_time = Some("not-our-process".to_owned());
        assert!(!alive(&tampered));
        assert!(!terminate(&tampered));
        remove(root);
        assert!(read(root).is_none());
    }
}
