//! Cross-process holder leases for shared-profile Chromium launches (upstream
//! `browser/launcher_holders.py`).
//!
//! A persistent profile has one browser launched by whichever process got there first; every
//! other Hermes process attaches and leaves a lease beside the launch record. The process
//! holding the record stops the browser only when no other live holder remains; otherwise it
//! hands the record to a live holder in this PID namespace and the last holder stops it.
//!
//! Liveness checks use both the PID and its recorded start time (a recycled PID is not the
//! process that wrote the lease), and leases from another PID namespace/boot are treated as
//! live because their PIDs cannot be checked from here. All decisions run under the records
//! directory's cross-process lock. Liveness is injectable through [`ProcessProbe`] so tests
//! stay deterministic without spawning processes or sleeping.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const LOCK_NAME: &str = ".holders.lock";

static NS_IDENTITY: LazyLock<Option<String>> = LazyLock::new(compute_ns_identity);

/// This process's PID namespace + boot identity on Linux (`<pid-ns-inode>:<boot-id>`), or
/// `None` where neither is readable (macOS/Windows/BSD); `None` matches only another `None`.
fn compute_ns_identity() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let inode = std::fs::metadata("/proc/self/ns/pid").ok()?.ino();
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_owned();
        (!boot.is_empty()).then(|| format!("{inode}:{boot}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn ns_identity() -> Option<&'static str> {
    NS_IDENTITY.as_deref()
}

/// Name suffix of this namespace's leases (`""` without an identity).
pub fn ns_tag() -> String {
    match ns_identity() {
        Some(identity) => {
            use sha2::{Digest as _, Sha256};
            let digest = Sha256::digest(identity.as_bytes());
            let hex: String = digest
                .iter()
                .take(6)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("-n{hex}")
        }
        None => String::new(),
    }
}

fn same_namespace(lease: &Lease) -> bool {
    lease.ns.as_deref() == ns_identity()
}

fn held_here(lease: &Lease) -> bool {
    lease.holder_pid == std::process::id() && same_namespace(lease)
}

/// Injectable process identity checks (`_pid_alive` / `_start_time` seams).
pub trait ProcessProbe: Send + Sync {
    fn is_alive(&self, pid: u32) -> bool;
    /// Opaque per-process start fingerprint; `None` when unavailable on this platform.
    fn start_time(&self, pid: u32) -> Option<u64>;
}

/// Production probe: `kill(pid, 0)` on Unix and `/proc/<pid>/stat` start ticks on Linux, with
/// a `ps` lstart hash fallback on other Unix hosts. Other platforms use process liveness alone.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProcessProbe;

impl SystemProcessProbe {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessProbe for SystemProcessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(unix)]
        {
            // Safe probe through the system `kill` utility (`kill -0` checks existence without
            // delivering a signal); tests inject a ProcessProbe instead of spawning.
            let program = if Path::new("/bin/kill").exists() {
                "/bin/kill"
            } else {
                "kill"
            };
            std::process::Command::new(program)
                .args(["-0", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
        #[cfg(not(unix))]
        {
            pid == std::process::id()
        }
    }

    fn start_time(&self, pid: u32) -> Option<u64> {
        if !self.is_alive(pid) {
            return None;
        }
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let tail = &stat[stat.rfind(')')? + 1..];
            let start = tail.split_whitespace().nth(19)?;
            return start.parse::<u64>().ok();
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let output = std::process::Command::new("ps")
                .args(["-o", "lstart=", "-p", &pid.to_string()])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            use sha2::{Digest as _, Sha256};
            let digest = Sha256::digest(trimmed.as_bytes());
            Some(u64::from_be_bytes(digest[..8].try_into().ok()?))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub holder_pid: u32,
    #[serde(default)]
    pub holder_start_time: Option<u64>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub start_time: Option<u64>,
    #[serde(default)]
    pub user_data_dir: String,
    #[serde(default, rename = "ns")]
    pub ns: Option<String>,
}

/// Lease file beside the launch record: `<record-stem>@<pid><ns-tag>.lease`.
pub fn lease_path(record: &Path, holder_pid: u32) -> PathBuf {
    let stem = record
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("launch");
    record.with_file_name(format!("{stem}@{holder_pid}{}.lease", ns_tag()))
}

/// Acquire the records directory's exclusive cross-process lock.
pub fn lock_records(records: &Path) -> Result<hermes_config::file_lock::FileLock, String> {
    std::fs::create_dir_all(records).map_err(|error| error.to_string())?;
    hermes_config::file_lock::FileLock::acquire(&records.join(LOCK_NAME))
        .map_err(|error| error.to_string())
}

fn load_lease(path: &Path) -> Option<Lease> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Lease>(text) {
        Ok(lease) => Some(lease),
        Err(_) => {
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn atomic_write(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let rendered = serde_json::to_string(value).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("lease.tmp");
    std::fs::write(&temporary, rendered).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

/// Record that this process holds the browser named by `record_path` (caller holds the records lock).
pub fn write_lease(
    record_path: &Path,
    pid: Option<u32>,
    start_time: Option<u64>,
    user_data_dir: &str,
    probe: &dyn ProcessProbe,
) -> Result<PathBuf, String> {
    let me = std::process::id();
    let lease = Lease {
        holder_pid: me,
        holder_start_time: probe.start_time(me),
        pid,
        start_time,
        user_data_dir: user_data_dir.to_owned(),
        ns: ns_identity().map(str::to_owned),
    };
    let path = lease_path(record_path, me);
    atomic_write(
        &path,
        &serde_json::to_value(&lease).map_err(|error| error.to_string())?,
    )?;
    Ok(path)
}

/// Drop this process's lease for `record_path` (idempotent).
pub fn drop_lease(record_path: &Path) {
    let _ = std::fs::remove_file(lease_path(record_path, std::process::id()));
}

fn holder_gone(lease: &Lease, probe: &dyn ProcessProbe) -> bool {
    same_namespace(lease) && !process_alive(lease.holder_pid, lease.holder_start_time, probe)
}

fn process_alive(pid: u32, start_time: Option<u64>, probe: &dyn ProcessProbe) -> bool {
    if !probe.is_alive(pid) {
        return false;
    }
    match (start_time, probe.start_time(pid)) {
        (None, _) => true,
        (Some(wanted), Some(actual)) => wanted == actual,
        (Some(_), None) => false,
    }
}

/// Leases of other live processes on the browser `record_path` names (caller holds the records
/// lock). A lease of a dead holder, or one naming an earlier browser on the same PID, is
/// removed; a lease from another namespace counts as live.
pub fn other_live_holders(
    record_path: &Path,
    browser_start_time: Option<u64>,
    probe: &dyn ProcessProbe,
) -> Vec<Lease> {
    let mut holders = Vec::new();
    let Some(parent) = record_path.parent() else {
        return holders;
    };
    let Some(stem) = record_path.file_stem().and_then(|value| value.to_str()) else {
        return holders;
    };
    let prefix = format!("{stem}@");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return holders;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|value| value.to_str()) == Some("lease")
                && path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect();
    paths.sort();
    for path in paths {
        let Some(lease) = load_lease(&path) else {
            continue;
        };
        if held_here(&lease) {
            continue;
        }
        let other_launch = lease.start_time != browser_start_time
            && (same_namespace(&lease) || lease.start_time.is_some());
        if other_launch || holder_gone(&lease, probe) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        holders.push(lease);
    }
    holders
}

/// Leases whose holder is gone (caller holds the records lock): a lease outlives its launch
/// record when the browser died while its holder crashed.
pub fn drop_dead_leases(records: &Path, probe: &dyn ProcessProbe) {
    let Ok(entries) = std::fs::read_dir(records) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("lease") {
            continue;
        }
        let Some(lease) = load_lease(&path) else {
            continue;
        };
        if !held_here(&lease) && holder_gone(&lease, probe) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The live holder a record can be handed to: one in this namespace (a PID from another
/// namespace names nobody here, so a record handed there could never be stopped from here).
pub fn successor(holders: &[Lease]) -> Option<&Lease> {
    holders.iter().find(|lease| same_namespace(lease))
}

/// Make `holder` the launch record's owner: every reaper now sees a live owner, and the holder
/// stops the browser when it is the last one out.
pub fn hand_over_record(record_path: &Path, holder: &Lease) -> Result<(), String> {
    let text = std::fs::read_to_string(record_path).map_err(|error| error.to_string())?;
    let mut record: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    let Some(object) = record.as_object_mut() else {
        return Err("launch record is not a JSON object".to_owned());
    };
    object.insert("owner_pid".to_owned(), Value::from(holder.holder_pid));
    object.insert(
        "owner_start_time".to_owned(),
        holder
            .holder_start_time
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    atomic_write(record_path, &record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeProbe {
        alive: Mutex<std::collections::HashMap<u32, Option<u64>>>,
    }

    impl FakeProbe {
        fn new(entries: &[(u32, Option<u64>)]) -> Self {
            Self {
                alive: Mutex::new(entries.iter().copied().collect()),
            }
        }

        fn kill(&self, pid: u32) {
            self.alive.lock().unwrap().remove(&pid);
        }
    }

    impl ProcessProbe for FakeProbe {
        fn is_alive(&self, pid: u32) -> bool {
            self.alive.lock().unwrap().contains_key(&pid)
        }

        fn start_time(&self, pid: u32) -> Option<u64> {
            self.alive.lock().unwrap().get(&pid).copied().flatten()
        }
    }

    fn write_raw_lease(
        record: &Path,
        pid: u32,
        holder_pid: u32,
        start: Option<u64>,
        holder_start: Option<u64>,
    ) -> PathBuf {
        let lease = Lease {
            holder_pid,
            holder_start_time: holder_start,
            pid: Some(pid),
            start_time: start,
            user_data_dir: "/tmp/profile".to_owned(),
            ns: ns_identity().map(str::to_owned),
        };
        let path = lease_path(record, holder_pid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();
        path
    }

    #[test]
    fn lease_path_carries_pid_and_namespace_tag_without_record_json_extension() {
        let path = lease_path(Path::new("/state/key-hash.json"), 123);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("key-hash@123"), "{name}");
        assert!(name.ends_with(".lease"), "{name}");
        assert_eq!(ns_tag().is_empty(), ns_identity().is_none());
    }

    #[test]
    fn dead_and_recycled_holders_are_reaped_and_live_successor_selected() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join("records");
        std::fs::create_dir_all(&records).unwrap();
        let record = records.join("key-abc.json");
        std::fs::write(
            &record,
            r#"{"key":"k","engine":"chromium","cdp_url":"ws://x"}"#,
        )
        .unwrap();
        let probe = FakeProbe::new(&[
            (9001, Some(11)),
            (9002, Some(22)),
            (9003, Some(33)),
            (9004, Some(44)),
        ]);
        // Live holder on the same browser.
        let live = write_raw_lease(&record, 500, 9001, Some(77), Some(11));
        // Recycled holder pid: recorded start time no longer matches.
        let recycled = write_raw_lease(&record, 500, 9002, Some(77), Some(999));
        // Dead holder.
        let dead = write_raw_lease(&record, 500, 9003, Some(77), Some(33));
        probe.kill(9003);
        // Holder naming an earlier browser on the same pid is stale.
        let earlier = write_raw_lease(&record, 499, 9004, Some(76), Some(44));

        let _lock = lock_records(&records).unwrap();
        let holders = other_live_holders(&record, Some(77), &probe);
        assert_eq!(holders.len(), 1, "{holders:?}");
        assert_eq!(holders[0].holder_pid, 9001);
        assert!(!recycled.exists());
        assert!(!dead.exists());
        assert!(!earlier.exists());
        assert!(live.exists());
        let next = successor(&holders).unwrap();
        hand_over_record(&record, next).unwrap();
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        assert_eq!(updated["owner_pid"], 9001);
        assert_eq!(updated["owner_start_time"], 11);
        drop(_lock);
    }

    #[test]
    fn foreign_namespace_leases_count_as_live_and_are_not_successors() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join("records");
        std::fs::create_dir_all(&records).unwrap();
        let record = records.join("key-abc.json");
        let foreign = Lease {
            holder_pid: 4444,
            holder_start_time: Some(5),
            pid: Some(1),
            start_time: Some(9),
            user_data_dir: "/tmp".to_owned(),
            ns: Some("123:foreign".to_owned()),
        };
        let path = lease_path(&record, 4444);
        std::fs::write(&path, serde_json::to_string(&foreign).unwrap()).unwrap();
        let probe = FakeProbe::new(&[]);
        let _lock = lock_records(&records).unwrap();
        let holders = other_live_holders(&record, Some(9), &probe);
        assert_eq!(holders.len(), 1);
        assert!(successor(&holders).is_none());
        assert!(path.exists());
    }

    #[test]
    fn write_and_drop_lease_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join("records");
        let record = records.join("key.json");
        let probe = FakeProbe::new(&[(std::process::id(), Some(1))]);
        let path = write_lease(&record, Some(42), Some(7), "/tmp/udd", &probe).unwrap();
        assert!(path.exists());
        let loaded: Lease = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.holder_pid, std::process::id());
        assert_eq!(loaded.pid, Some(42));
        assert_eq!(loaded.start_time, Some(7));
        drop_lease(&record);
        assert!(!path.exists());
    }
}
