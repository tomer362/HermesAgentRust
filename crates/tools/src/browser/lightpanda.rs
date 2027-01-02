//! Lightpanda engine probes and orphan reaper (upstream `browser/lightpanda.py`).
//!
//! The HTTP cache flag (`--http-cache-dir`) only exists on newer Lightpanda builds; older
//! binaries fatally reject unknown arguments, so launching probes `lightpanda help` once per
//! binary through an injectable [`HelpProbe`]. Crashed Hermes processes can leave
//! `lightpanda serve` orphans behind; [`reap_orphaned_lightpanda`] reads the per-session state
//! records and only signals a PID after verifying its recorded start time and argv through an
//! injectable [`LightpandaProcessSystem`], so tests never spawn or signal a real process.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::browser::holders::{ProcessProbe, SystemProcessProbe};

pub const LIGHTPANDA_HTTP_CACHE_FLAG: &str = "--http-cache-dir";
const HELP_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const TERMINATE_POLL: Duration = Duration::from_millis(50);
#[cfg(unix)]
const TERMINATE_ATTEMPTS: usize = 100;

/// Injectable `<binary> help` output probe.
pub trait HelpProbe: Send + Sync {
    fn help(&self, binary: &Path) -> Result<String, String>;
}

/// Production probe: spawns `<binary> help` with piped output and a bounded 3s wait.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHelpProbe;

impl HelpProbe for SystemHelpProbe {
    fn help(&self, binary: &Path) -> Result<String, String> {
        help_output(binary, HELP_TIMEOUT)
    }
}

fn help_output(binary: &Path, timeout: Duration) -> Result<String, String> {
    use std::io::Read as _;
    let mut child = std::process::Command::new(binary)
        .arg("help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not run {} help: {error}", binary.display()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stdout) = stdout {
            let _ = stdout.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.to_string());
            }
        }
    }
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(format!("{stdout}\n{stderr}"))
}

/// True when `<binary> help` output advertises `--http-cache-dir`.
pub fn binary_supports_http_cache(binary: &Path, probe: &dyn HelpProbe) -> bool {
    probe
        .help(binary)
        .is_ok_and(|text| text.contains(LIGHTPANDA_HTTP_CACHE_FLAG))
}

/// Lightpanda state dir shared by launch records, logs and the HTTP cache.
pub fn state_dir(profile: &Path) -> PathBuf {
    profile.join("cache").join("browser-use").join("lightpanda")
}

/// Filesystem HTTP cache shared by every Lightpanda server this profile spawns.
pub fn http_cache_dir(profile: &Path) -> PathBuf {
    state_dir(profile).join("http-cache")
}

/// Injectable process identity + termination seam for the Lightpanda orphan reaper.
pub trait LightpandaProcessSystem: Send + Sync {
    fn owner_alive(&self, pid: u32) -> bool;
    /// True only when `pid` is verifiably the recorded `lightpanda serve` on `port`
    /// (including the recorded start-time fingerprint when one is present).
    fn is_recorded_lightpanda(&self, pid: u32, port: Option<u32>, start_time: Option<u64>) -> bool;
    fn terminate_tree(&self, pid: u32, start_time: Option<u64>) -> Result<(), String>;
}

/// Production process checks: `kill(pid, 0)`/start-time via [`SystemProcessProbe`], argv from
/// `/proc/<pid>/cmdline` on Linux or `ps -o command=` on other Unix hosts. Windows fails closed
/// (no reaping) so an unverifiable PID is never signalled.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemLightpandaProcesses;

fn process_argv(pid: u32) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            return Vec::new();
        };
        bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(output) = std::process::Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Vec::new()
    }
}

impl LightpandaProcessSystem for SystemLightpandaProcesses {
    fn owner_alive(&self, pid: u32) -> bool {
        SystemProcessProbe.is_alive(pid)
    }

    fn is_recorded_lightpanda(&self, pid: u32, port: Option<u32>, start_time: Option<u64>) -> bool {
        if !SystemProcessProbe.is_alive(pid) {
            return false;
        }
        if let Some(expected) = start_time
            && SystemProcessProbe.start_time(pid) != Some(expected)
        {
            return false;
        }
        let argv = process_argv(pid);
        let Some(executable) = argv.first() else {
            return false;
        };
        let name = Path::new(executable)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !name.contains("lightpanda") || !argv.iter().skip(1).any(|arg| arg == "serve") {
            return false;
        }
        match port {
            Some(port) => argv.iter().any(|arg| arg == &port.to_string()),
            None => true,
        }
    }

    fn terminate_tree(&self, pid: u32, start_time: Option<u64>) -> Result<(), String> {
        #[cfg(unix)]
        {
            if let Some(expected) = start_time
                && SystemProcessProbe.start_time(pid) != Some(expected)
            {
                return Err(format!(
                    "refusing to kill pid {pid}: start time no longer matches the record"
                ));
            }
            let kill = |signal: &str| -> Result<(), String> {
                let status = std::process::Command::new("kill")
                    .args([signal, &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_err(|error| format!("could not signal pid {pid}: {error}"))?;
                status
                    .success()
                    .then_some(())
                    .ok_or_else(|| format!("kill {signal} failed for pid {pid}"))
            };
            if let Err(error) = kill("-TERM") {
                if !SystemProcessProbe.is_alive(pid) {
                    return Ok(());
                }
                return Err(error);
            }
            for _ in 0..TERMINATE_ATTEMPTS {
                if !SystemProcessProbe.is_alive(pid) {
                    return Ok(());
                }
                std::thread::sleep(TERMINATE_POLL);
            }
            if SystemProcessProbe.is_alive(pid) {
                let _ = kill("-KILL");
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (pid, start_time);
            Err("lightpanda orphan reaping is unsupported on this platform".to_owned())
        }
    }
}

/// Kill `lightpanda serve` processes whose owning Hermes process is gone; returns the count.
///
/// Records owned by this process are left alone (safer than upstream's tracked-server map: a
/// record this process owns is treated as live). A live foreign owner is never touched. A PID is
/// only signalled after `is_recorded_lightpanda` confirms its identity; every record is removed
/// after inspection (corrupt records included).
pub fn reap_orphaned_lightpanda(profile: &Path, system: &dyn LightpandaProcessSystem) -> usize {
    let state_dir = state_dir(profile);
    let Ok(entries) = std::fs::read_dir(&state_dir) else {
        return 0;
    };
    let mut records: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    records.sort();
    let mut reaped = 0;
    for record_path in records {
        let Ok(text) = std::fs::read_to_string(&record_path) else {
            let _ = std::fs::remove_file(&record_path);
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            let _ = std::fs::remove_file(&record_path);
            continue;
        };
        let Some(object) = value.as_object() else {
            let _ = std::fs::remove_file(&record_path);
            continue;
        };
        let owner_pid = object
            .get("owner_pid")
            .and_then(Value::as_u64)
            .map(|value| value as u32);
        if owner_pid == Some(std::process::id()) {
            continue;
        }
        if let Some(owner) = owner_pid
            && system.owner_alive(owner)
        {
            continue;
        }
        let pid = object
            .get("pid")
            .and_then(Value::as_u64)
            .map(|value| value as u32);
        let port = object
            .get("port")
            .and_then(Value::as_u64)
            .map(|value| value as u32);
        let start_time = object.get("start_time").and_then(Value::as_u64);
        if let Some(pid) = pid
            && system.is_recorded_lightpanda(pid, port, start_time)
            && system.terminate_tree(pid, start_time).is_ok()
        {
            reaped += 1;
        }
        let _ = std::fs::remove_file(&record_path);
    }
    reaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeHelp {
        output: Result<String, String>,
        calls: Mutex<Vec<String>>,
    }

    impl HelpProbe for FakeHelp {
        fn help(&self, binary: &Path) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(binary.display().to_string());
            self.output.clone()
        }
    }

    #[test]
    fn http_cache_support_is_derived_from_probe_output() {
        let binary = Path::new("/opt/lightpanda");
        let yes = FakeHelp {
            output: Ok("Usage: lightpanda serve --http-cache-dir <dir>\n".to_owned()),
            calls: Mutex::new(Vec::new()),
        };
        assert!(binary_supports_http_cache(binary, &yes));
        assert_eq!(yes.calls.lock().unwrap().as_slice(), ["/opt/lightpanda"]);
        let no = FakeHelp {
            output: Ok("Usage: lightpanda serve --host --port\n".to_owned()),
            calls: Mutex::new(Vec::new()),
        };
        assert!(!binary_supports_http_cache(binary, &no));
        let failed = FakeHelp {
            output: Err("boom".to_owned()),
            calls: Mutex::new(Vec::new()),
        };
        assert!(!binary_supports_http_cache(binary, &failed));
    }

    struct FakeProcesses {
        live: Vec<u32>,
        lightpanda: Vec<u32>,
        fail_kill: Vec<u32>,
        terminated: Mutex<Vec<u32>>,
    }

    impl LightpandaProcessSystem for FakeProcesses {
        fn owner_alive(&self, pid: u32) -> bool {
            self.live.contains(&pid)
        }

        fn is_recorded_lightpanda(
            &self,
            pid: u32,
            _port: Option<u32>,
            _start_time: Option<u64>,
        ) -> bool {
            self.lightpanda.contains(&pid)
        }

        fn terminate_tree(&self, pid: u32, _start_time: Option<u64>) -> Result<(), String> {
            if self.fail_kill.contains(&pid) {
                return Err("refused".to_owned());
            }
            self.terminated.lock().unwrap().push(pid);
            Ok(())
        }
    }

    fn write_record(dir: &Path, name: &str, value: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), value).unwrap();
    }

    #[test]
    fn orphan_reaper_reaps_dead_owners_verifies_identity_and_cleans_bad_records() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let dir = state_dir(&profile);
        // Dead owner + verified lightpanda pid -> reaped.
        write_record(
            &dir,
            "dead.json",
            r#"{"pid": 4242, "port": 9222, "owner_pid": 99999, "start_time": 77}"#,
        );
        // Live foreign owner -> untouched and record kept.
        write_record(
            &dir,
            "live.json",
            r#"{"pid": 5151, "port": 9223, "owner_pid": 88888, "start_time": 11}"#,
        );
        // Dead owner but the PID no longer looks like lightpanda -> no kill, record removed.
        write_record(
            &dir,
            "recycled.json",
            r#"{"pid": 6161, "port": 9224, "owner_pid": 99999, "start_time": 22}"#,
        );
        // Corrupt JSON and non-object records -> removed without signalling.
        write_record(&dir, "broken.json", "not-json");
        write_record(&dir, "list.json", "[1, 2]");
        // Record owned by this process -> treated as live.
        write_record(
            &dir,
            "own.json",
            &format!(
                r#"{{"pid": 7171, "port": 9225, "owner_pid": {}}}"#,
                std::process::id()
            ),
        );
        // Dead owner, identity matches but termination fails -> not counted, record still removed.
        write_record(
            &dir,
            "failing.json",
            r#"{"pid": 8181, "port": 9226, "owner_pid": 99999}"#,
        );
        // Lease sidecars are ignored.
        std::fs::write(dir.join("dead@4242.lease"), "{}").unwrap();

        let system = FakeProcesses {
            live: vec![88888],
            lightpanda: vec![4242, 8181],
            fail_kill: vec![8181],
            terminated: Mutex::new(Vec::new()),
        };
        assert_eq!(reap_orphaned_lightpanda(&profile, &system), 1);
        assert_eq!(system.terminated.lock().unwrap().as_slice(), [4242]);
        assert!(!dir.join("dead.json").exists());
        assert!(!dir.join("recycled.json").exists());
        assert!(!dir.join("broken.json").exists());
        assert!(!dir.join("list.json").exists());
        assert!(!dir.join("failing.json").exists());
        assert!(dir.join("live.json").exists());
        assert!(dir.join("own.json").exists());
        assert!(dir.join("dead@4242.lease").exists());
        // Second run leaves only the live/own records.
        assert_eq!(reap_orphaned_lightpanda(&profile, &system), 0);
    }

    #[test]
    fn orphan_reaper_handles_missing_state_dir() {
        let temp = tempfile::tempdir().unwrap();
        let system = FakeProcesses {
            live: Vec::new(),
            lightpanda: Vec::new(),
            fail_kill: Vec::new(),
            terminated: Mutex::new(Vec::new()),
        };
        assert_eq!(
            reap_orphaned_lightpanda(&temp.path().join("profile"), &system),
            0
        );
    }
}
