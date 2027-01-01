//! Gateway pid file, in upstream's record format (`gateway/status.py:_build_pid_record`).
//!
//! The record is `{"pid", "kind", "argv", "start_time", "hermes_home", "pidns"}`; a bare integer
//! (legacy) also parses. `start_time` is an integer fingerprint: Linux `/proc/<pid>/stat` field 22
//! (clock ticks), elsewhere the process birth time in centiseconds, as upstream's psutil path.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

pub const PID_FILE: &str = "gateway.pid";
/// `_GATEWAY_KIND` upstream.
pub const GATEWAY_KIND: &str = "hermes-gateway";
/// `START_TIME_DRIFT_TOLERANCE` upstream: both fingerprint scales are x100, so 200 is 2 s.
pub const START_TIME_DRIFT_TOLERANCE: i64 = 200;

#[derive(Clone, Debug, PartialEq)]
pub struct GatewayPid {
    pub pid: u32,
    pub kind: Option<String>,
    pub argv: Vec<String>,
    pub start_time: Option<i64>,
    pub hermes_home: Option<String>,
    pub pidns: Option<String>,
}

pub fn path(root: &Path) -> PathBuf {
    root.join(PID_FILE)
}

fn build_record(root: &Path, pid: u32) -> Value {
    json!({
        "pid": pid,
        "kind": GATEWAY_KIND,
        "argv": std::env::args().collect::<Vec<_>>(),
        "start_time": process_start_time(pid),
        "hermes_home": root.canonicalize().unwrap_or_else(|_| root.to_path_buf()).display().to_string(),
        "pidns": pid_namespace_id(),
    })
}

fn create_exclusive(file: &Path, record: &Value) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(file)?;
    if let Err(error) = handle.write_all(record.to_string().as_bytes()) {
        let _ = fs::remove_file(file);
        return Err(error);
    }
    Ok(())
}

/// Write this gateway's pid record with `O_CREAT|O_EXCL` (`write_pid_file`). An existing record
/// of a live gateway is never replaced; a stale one is removed only after its staleness is
/// verified, and the exclusive create then decides any race.
pub fn write(root: &Path, pid: u32) -> Result<()> {
    // Serialize the whole check-and-replace: without this, two writers that both saw the same
    // stale file could each remove the other's fresh record and both create one.
    let _guard = lock_writers(root)?;
    let file = path(root);
    let record = build_record(root, pid);
    for _ in 0..2 {
        match create_exclusive(&file, &record) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("write gateway pid file"),
        }
        if let Some(existing) = read(root)
            && existing.pid != pid
            && alive(&existing)
        {
            bail!("gateway already running (pid {})", existing.pid);
        }
        match fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("remove stale gateway pid file"),
        }
    }
    bail!("gateway pid file was recreated by another process")
}

/// Exclusive lock (`flock` / `LockFileEx`) on `<root>/gateway.pid.lock`, released when the returned file drops.
fn lock_writers(root: &Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let handle = options
        .open(root.join(format!("{PID_FILE}.lock")))
        .context("open gateway pid lock")?;
    handle.lock().context("lock gateway pid file")?;
    Ok(handle)
}

/// Read the pid file (`_read_json_file(bare_pid_ok=True)`); `None` when missing, empty, or junk.
pub fn read(root: &Path) -> Option<GatewayPid> {
    let bytes = fs::read(path(root)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return None;
    }
    let value = serde_json::from_str::<Value>(text)
        .ok()
        .or_else(|| text.parse::<i64>().ok().map(Value::from))?;
    let value = match value {
        Value::Number(number) if number.is_i64() => json!({"pid": number}),
        other => other,
    };
    let object = value.as_object()?;
    let pid = integer(object.get("pid")?)?;
    let pid = u32::try_from(pid).ok().filter(|pid| *pid != 0)?;
    let string = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(GatewayPid {
        pid,
        kind: string("kind"),
        argv: object
            .get("argv")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        start_time: object.get("start_time").and_then(integer),
        hermes_home: string("hermes_home"),
        pidns: object.get("pidns").and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }),
    })
}

/// Python `int(x)` over the JSON shapes a record may hold.
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

pub fn remove(root: &Path) {
    let _ = fs::remove_file(path(root));
}

/// Whether the process exists and is not a zombie. `EPERM` from `kill(pid, 0)` means it exists.
pub fn is_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // The state field follows the parenthesized comm: "123 (sleep) S ...".
        let state = stat
            .rsplit(|byte| *byte == b')')
            .next()
            .and_then(|rest| rest.iter().find(|byte| !byte.is_ascii_whitespace()));
        state.is_some_and(|state| *state != b'Z')
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // `kill(pid, 0)`: success or EPERM both mean the process exists.
        let exists = rustix::process::Pid::from_raw(pid as i32).is_some_and(|pid| {
            match rustix::process::test_kill_process(pid) {
                Ok(()) => true,
                Err(error) => error == rustix::io::Errno::PERM,
            }
        });
        exists && !is_zombie(pid)
    }
    #[cfg(not(unix))]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
    }
}

/// `ps -o stat=` starts with `Z` for a zombie (macOS/BSD).
#[cfg(all(unix, not(target_os = "linux")))]
fn is_zombie(pid: u32) -> bool {
    ps_field(pid, "stat").is_some_and(|stat| stat.starts_with('Z'))
}

/// One `ps -o <field>= -p <pid>` column, `None` when the process is gone. The workspace forbids
/// `unsafe`, which rules out `proc_pidinfo`/`sysctl` FFI, so BSD hosts read the process table
/// through `ps` in the C locale.
#[cfg(all(unix, not(target_os = "linux")))]
fn ps_field(pid: u32, field: &str) -> Option<String> {
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// Stable per-process start-time fingerprint (`_get_process_start_time`), or `None`.
pub fn process_start_time(pid: u32) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        // Field 22 counted after comm's last ")": comm may hold spaces.
        let rest = stat.rsplit(|byte| *byte == b')').next()?;
        let field = rest
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|part| !part.is_empty())
            .nth(19)?;
        String::from_utf8_lossy(field).parse().ok()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // Birth time in centiseconds, like upstream's psutil path (second resolution here, well
        // inside the 2 s drift tolerance).
        let started = ps_field(pid, "lstart")?;
        let naive = chrono::NaiveDateTime::parse_from_str(&started, "%a %b %e %H:%M:%S %Y").ok()?;
        Some(naive.and_utc().timestamp() * 100)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// `pid_namespace_id`: the `/proc/self/ns/pid` inode on Linux, `None` elsewhere.
pub fn pid_namespace_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let link = fs::read_link("/proc/self/ns/pid").ok()?;
        let text = link.to_string_lossy();
        let start = text.find('[')? + 1;
        let end = text[start..].find(']')? + start;
        let digits = &text[start..end];
        (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| digits.to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `start_time_fingerprints_match`: same incarnation when the readings agree within `tolerance`.
pub fn start_times_match(recorded: i64, current: i64, tolerance: i64) -> bool {
    (current - recorded).abs() <= tolerance
}

/// `_start_times_conflict`: true only when BOTH start times are known and disagree. Upstream
/// compares exactly here but allows a 2 s drift where it reconciles liveness (macOS boot-time
/// adjustment, #117505); a recycled pid is never that close, so the tolerance is applied here.
pub fn start_times_conflict(recorded: Option<i64>, current: Option<i64>) -> bool {
    match (recorded, current) {
        (Some(recorded), Some(current)) => {
            !start_times_match(recorded, current, START_TIME_DRIFT_TOLERANCE)
        }
        _ => false,
    }
}

/// `_live_pid_from_record`: the record's process exists and passes the pid-reuse guard.
/// A record of another kind is not a gateway pid file.
pub fn alive(record: &GatewayPid) -> bool {
    if record
        .kind
        .as_deref()
        .is_some_and(|kind| kind != GATEWAY_KIND)
    {
        return false;
    }
    is_alive(record.pid) && !start_times_conflict(record.start_time, process_start_time(record.pid))
}

/// Ask the recorded process to terminate gracefully (SIGTERM / `taskkill /T`), after re-verifying
/// its identity.
pub fn terminate(record: &GatewayPid) -> bool {
    if !alive(record) {
        return false;
    }
    #[cfg(unix)]
    {
        rustix::process::Pid::from_raw(record.pid as i32).is_some_and(|pid| {
            rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
        })
    }
    #[cfg(not(unix))]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &record.pid.to_string(), "/T"])
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// Force-kill the recorded process (SIGKILL / `taskkill /T /F`) after re-verifying its identity.
pub fn force_kill(record: &GatewayPid) -> bool {
    if !alive(record) {
        return false;
    }
    #[cfg(unix)]
    {
        rustix::process::Pid::from_raw(record.pid as i32).is_some_and(|pid| {
            rustix::process::kill_process(pid, rustix::process::Signal::KILL).is_ok()
        })
    }
    #[cfg(not(unix))]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &record.pid.to_string(), "/T", "/F"])
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn pid_file_round_trips_in_the_upstream_format() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        assert!(read(root).is_none());
        write(root, std::process::id()).unwrap();
        let stored = read(root).unwrap();
        assert_eq!(stored.pid, std::process::id());
        assert_eq!(stored.kind.as_deref(), Some(GATEWAY_KIND));
        assert!(stored.hermes_home.is_some());
        assert!(is_alive(std::process::id()));
        assert!(alive(&stored));
        let mut tampered = stored.clone();
        tampered.start_time = Some(stored.start_time.unwrap_or(0) + 10_000);
        if stored.start_time.is_some() {
            assert!(!alive(&tampered));
            assert!(!terminate(&tampered));
            assert!(!force_kill(&tampered));
        }
        let mut foreign = stored.clone();
        foreign.kind = Some("other".into());
        assert!(!alive(&foreign));
        remove(root);
        assert!(read(root).is_none());
    }

    #[test]
    fn upstream_records_and_bare_pids_parse() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        fs::write(
            path(root),
            r#"{"pid": 4242, "kind": "hermes-gateway", "argv": ["hermes", "gateway", "run"], "start_time": 123456, "hermes_home": "/h", "pidns": "4026531836"}"#,
        )
        .unwrap();
        let record = read(root).unwrap();
        assert_eq!(record.pid, 4242);
        assert_eq!(record.start_time, Some(123_456));
        assert_eq!(record.argv, ["hermes", "gateway", "run"]);
        assert_eq!(record.pidns.as_deref(), Some("4026531836"));
        fs::write(path(root), "777\n").unwrap();
        assert_eq!(read(root).unwrap().pid, 777);
        fs::write(path(root), "").unwrap();
        assert!(read(root).is_none());
    }

    #[test]
    fn conflict_rule_needs_both_times_and_tolerates_drift() {
        assert!(!start_times_conflict(None, Some(5)));
        assert!(!start_times_conflict(Some(5), None));
        assert!(!start_times_conflict(Some(1000), Some(1150)));
        assert!(start_times_conflict(Some(1000), Some(1201)));
    }

    #[test]
    fn write_never_replaces_a_live_record_but_replaces_a_stale_one() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        write(root, std::process::id()).unwrap();
        // Another pid cannot take over while ours is alive.
        assert!(write(root, std::process::id() + 1).is_err());
        // A dead recorded process is stale and gets replaced.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        fs::write(path(root), format!("{{\"pid\": {dead}}}")).unwrap();
        write(root, std::process::id()).unwrap();
        assert_eq!(read(root).unwrap().pid, std::process::id());
    }

    #[test]
    fn racing_writers_over_a_stale_file_produce_exactly_one_winner() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().to_path_buf();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        // Both contenders must be live processes, or the loser's record would count as stale.
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let contenders = [std::process::id(), sleeper.id()];
        let wins: usize = (0..10)
            .map(|_| {
                fs::write(path(&root), format!("{{\"pid\": {dead}}}")).unwrap();
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
                let handles: Vec<_> = contenders
                    .into_iter()
                    .map(|pid| {
                        let root = root.clone();
                        let barrier = barrier.clone();
                        std::thread::spawn(move || {
                            barrier.wait();
                            write(&root, pid).is_ok()
                        })
                    })
                    .collect();
                let ok = handles
                    .into_iter()
                    .filter(|_| true)
                    .map(|handle| handle.join().unwrap())
                    .filter(|ok| *ok)
                    .count();
                remove(&root);
                ok
            })
            .inspect(|ok| assert_eq!(*ok, 1))
            .sum();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert_eq!(wins, 10);
    }
}
