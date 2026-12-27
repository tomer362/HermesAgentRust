//! File-backed background process output logs (upstream
//! `terminal_backends/process_registry_output_log.py`).
//!
//! Profile-bound local background processes write stdout+stderr to `logs/process-output/<id>.log`
//! (owner-only, append) and the shell wrapper records its exit status in `<id>.exit`. An
//! interpreter adopting the checkpoint in another process tails the same file and collects the
//! recorded exit instead of losing the process with its spawning pipe. Logs are retained while
//! running and until their recorded exit ages past the completed-result retention window.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::capture::decode;
use crate::registry::RESULT_RETENTION_SECONDS;

/// Maximum bytes drained after the process ended (an orphaned grandchild may keep appending).
pub const FINAL_DRAIN_MAX_BYTES: usize = 1 << 20;

pub fn output_dir(profile: &Path) -> PathBuf {
    profile.join("logs").join("process-output")
}

pub fn ensure_output_dir(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn exit_path(log: &Path) -> PathBuf {
    log.with_extension("exit")
}

/// Prefix `command` so the shell writes its exit status beside the log: an interpreter that adopts
/// the process after the spawner exited has no `Popen` to wait on.
pub fn record_exit_command(log: &Path, command: &str) -> String {
    let target = crate::shell_state::shell_quote(&exit_path(log).to_string_lossy());
    format!(
        "__hermes_exit_file={target}; trap 'printf \"%s\\n\" \"$?\" > \"$__hermes_exit_file\"' EXIT\n{command}"
    )
}

pub fn recorded_exit_code(log: &Path) -> Option<i64> {
    let text = fs::read_to_string(exit_path(log)).ok()?;
    text.trim().parse::<i64>().ok()
}

/// Owner-only append descriptor for the child's stdout+stderr (the parent closes its copy).
pub fn open_output_log(log: &Path) -> io::Result<File> {
    if let Some(parent) = log.parent() {
        ensure_output_dir(parent)?;
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .append(true)
        .open(log)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

/// A checkpointed log path, only when it names this profile's output directory and a `.log` file.
pub fn adoptable_log(path: &str, output_dir: &Path) -> Option<PathBuf> {
    if path.trim().is_empty() {
        return None;
    }
    let log = PathBuf::from(path);
    if log.parent() != Some(output_dir) || log.extension().and_then(|ext| ext.to_str()) != Some("log")
    {
        return None;
    }
    Some(log)
}

/// Remove exited logs whose `.exit` marker is older than the result retention window. A log with
/// no `.exit` marker is only pruned by age (a quiet process can run longer than the retention).
pub fn prune_output_logs(directory: &Path, now_secs: f64) -> usize {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    let cutoff = now_secs - RESULT_RETENTION_SECONDS;
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_exit = path.extension().and_then(|ext| ext.to_str()) == Some("exit");
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("proc_") {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            _ => continue,
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs_f64())
            .unwrap_or(0.0);
        if modified >= cutoff {
            continue;
        }
        if is_exit {
            let log = path.with_extension("log");
            let _ = fs::remove_file(&log);
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("log")
            && !exit_path(&path).exists()
        {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Read bytes appended since `offset`, returning decoded text. Handles a rotated/shrunk file by
/// restarting from byte 0. Invalid UTF-8 bytes are replaced (streaming decoder state is owned by
/// the caller).
pub fn read_log_delta(
    log: &Path,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    limit: usize,
) -> io::Result<String> {
    let mut file = File::open(log)?;
    let length = file.metadata()?.len();
    if length < *offset {
        *offset = 0;
        pending.clear();
    }
    file.seek(SeekFrom::Start(*offset))?;
    let remaining = (length - *offset).min(limit as u64) as usize;
    let mut buffer = vec![0u8; remaining];
    let mut total = 0usize;
    while total < remaining {
        let count = file.read(&mut buffer[total..])?;
        if count == 0 {
            break;
        }
        total += count;
    }
    if total == 0 {
        return Ok(String::new());
    }
    *offset += total as u64;
    Ok(crate::capture::decode(pending, &buffer[..total]))
}

/// Drain remaining bytes (bounded) and return decoded text for `process.append`.
pub fn drain_tail(log: &Path, offset: &mut u64, pending: &mut Vec<u8>) -> String {
    let mut out = String::new();
    let mut drained = 0usize;
    while drained < FINAL_DRAIN_MAX_BYTES {
        let before = *offset;
        let mut more = Vec::new();
        match read_log_bytes(log, offset, &mut more) {
            Ok(true) => {
                drained += more.len();
                out.push_str(&decode(pending, &more));
                if *offset == before {
                    break;
                }
            }
            _ => break,
        }
    }
    if !pending.is_empty() {
        out.push_str(&String::from_utf8_lossy(pending));
        pending.clear();
    }
    out
}

fn read_log_bytes(log: &Path, offset: &mut u64, out: &mut Vec<u8>) -> io::Result<bool> {
    let mut file = File::open(log)?;
    let length = file.metadata()?.len();
    if length <= *offset {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(*offset))?;
    let mut buffer = vec![0u8; (length - *offset).min(FINAL_DRAIN_MAX_BYTES as u64) as usize];
    let count = file.read(&mut buffer)?;
    *offset += count as u64;
    out.extend_from_slice(&buffer[..count]);
    Ok(count > 0)
}

pub fn modified_secs(path: &Path) -> f64 {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Write helper used by tests/fakes to simulate a shell writing output to the log.
pub fn append_log(log: &Path, text: &str) -> io::Result<()> {
    let mut file = open_output_log(log)?;
    file.write_all(text.as_bytes())
}

pub fn write_exit_marker(log: &Path, code: i64) -> io::Result<()> {
    fs::write(exit_path(log), format!("{code}\n"))
}

pub fn retention_cutoff(now_secs: f64) -> f64 {
    now_secs - RESULT_RETENTION_SECONDS
}

pub fn sleep_step() -> Duration {
    Duration::from_millis(20)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn adoptable_log_only_accepts_profile_output_dir_and_log_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs/process-output");
        let good = logs.join("proc_abc.log");
        assert_eq!(
            adoptable_log(&good.to_string_lossy(), &logs),
            Some(good.clone())
        );
        assert_eq!(adoptable_log("", &logs), None);
        assert_eq!(
            adoptable_log(&dir.path().join("other.log").to_string_lossy(), &logs),
            None
        );
        assert_eq!(
            adoptable_log(&logs.join("proc_abc.txt").to_string_lossy(), &logs),
            None
        );
        assert_eq!(
            adoptable_log("../proc_abc.log", &logs),
            None
        );
    }

    #[test]
    fn log_lifecycle_prunes_only_old_exited_logs() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs/process-output");
        ensure_output_dir(&logs).unwrap();
        let old = logs.join("proc_old.log");
        let fresh = logs.join("proc_fresh.log");
        let running = logs.join("proc_running.log");
        append_log(&old, "old\n").unwrap();
        write_exit_marker(&old, 0).unwrap();
        append_log(&fresh, "fresh\n").unwrap();
        write_exit_marker(&fresh, 0).unwrap();
        append_log(&running, "running\n").unwrap();
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs((RESULT_RETENTION_SECONDS as u64) + 60);
        for path in [&old, &exit_path(&old), &running] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }
        let now_secs = now.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert_eq!(prune_output_logs(&logs, now_secs), 2);
        assert!(!old.exists() && !exit_path(&old).exists());
        assert!(!running.exists());
        assert!(fresh.exists() && exit_path(&fresh).exists());
    }

    #[cfg(unix)]
    #[test]
    fn record_exit_command_writes_status_beside_log_and_creates_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("proc_cmd.log");
        let command = record_exit_command(&log, "exit 7");
        let status = std::process::Command::new("bash")
            .args(["-c", &command])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(recorded_exit_code(&log), Some(7));

        append_log(&log, "hello").unwrap();
        let mode = fs::metadata(&log).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn log_delta_reads_appends_and_restarts_after_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("proc_delta.log");
        append_log(&log, "abc").unwrap();
        let mut offset = 0;
        let mut pending: Vec<u8> = Vec::new();
        let mut text = String::new();
        loop {
            let mut chunk: Vec<u8> = Vec::new();
            let mut scratch: Vec<u8> = Vec::new();
            let _ = read_log_bytes(&log, &mut offset, &mut chunk).unwrap();
            if chunk.is_empty() {
                break;
            }
            text.push_str(&crate::capture::decode(&mut scratch, &chunk));
            let _ = &mut pending;
        }
        assert_eq!(text, "abc");
        let mut pending: Vec<u8> = Vec::new();
        assert_eq!(
            read_log_delta(&log, &mut offset, &mut pending, 16).unwrap(),
            ""
        );
        append_log(&log, "def").unwrap();
        assert_eq!(
            read_log_delta(&log, &mut offset, &mut pending, 16).unwrap(),
            "def"
        );
        fs::write(&log, "x").unwrap();
        assert_eq!(
            read_log_delta(&log, &mut offset, &mut pending, 16).unwrap(),
            "x"
        );
        assert_eq!(offset, 1);
    }
}
