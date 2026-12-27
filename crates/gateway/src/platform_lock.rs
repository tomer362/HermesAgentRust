//! Machine-local scoped platform locks, modelled on upstream `gateway/status.py`
//! (`acquire_scoped_lock`) and `gateway/status_scoped_locks.py`.
//!
//! Slack acquires a `slack-app-token` lock keyed by the app token's hash so a second gateway on
//! the same machine cannot open a competing Socket Mode connection; Discord acquires a
//! `discord-bot-token` lock keyed by the bot token hash for the same reason. Lock records carry the owner
//! PID and process start-time fingerprint; dead or recycled holders are reclaimed, live foreign
//! holders are refused. The lock directory is `HERMES_GATEWAY_LOCK_DIR` when set, otherwise
//! `$XDG_STATE_HOME/hermes/locks` (or `~/.local/state/hermes/locks`).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use hermes_config::gateway_pid::{is_alive, process_start_time, start_times_conflict};

/// Upstream scope for Slack Socket Mode app-token locking.
pub const SLACK_APP_TOKEN_SCOPE: &str = "slack-app-token";
/// Upstream scope for Discord bot-token locking (`gateway/plugins/platforms/discord/adapter.py`).
pub const DISCORD_BOT_TOKEN_SCOPE: &str = "discord-bot-token";

/// Resolve the cross-profile lock directory (upstream `_get_lock_dir`).
pub fn default_lock_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("HERMES_GATEWAY_LOCK_DIR")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir);
    }
    if let Ok(state_home) = std::env::var("XDG_STATE_HOME") {
        let path = PathBuf::from(state_home);
        if path.is_absolute() {
            return path.join("hermes").join("locks");
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local")
        .join("state")
        .join("hermes")
        .join("locks")
}

/// Upstream `_scope_hash`: first 16 hex chars of SHA-256 over the identity (never the secret).
pub fn scope_hash(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Upstream `_get_scope_lock_path`: `<lock_dir>/<scope>-<hash16>.lock`.
pub fn scoped_lock_path(lock_dir: &Path, scope: &str, identity: &str) -> PathBuf {
    lock_dir.join(format!("{scope}-{}.lock", scope_hash(identity)))
}

/// Result of attempting to acquire a scoped lock.
#[derive(Debug)]
pub enum LockOutcome {
    Acquired(ScopedLockGuard),
    Conflict { pid: Option<u32>, message: String },
}

/// Holds a scoped lock file until dropped or explicitly released.
#[derive(Debug)]
pub struct ScopedLockGuard {
    path: PathBuf,
    released: bool,
}

impl ScopedLockGuard {
    /// Lock file path (useful for diagnostics/tests).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Release the lock file. Idempotent.
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for ScopedLockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn build_record(scope: &str, identity: &str, home: Option<&Path>) -> Value {
    let pid = std::process::id();
    let hermes_home = home
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
        .unwrap_or_default();
    json!({
        "pid": pid,
        "start_time": process_start_time(pid),
        "hermes_home": if hermes_home.as_os_str().is_empty() {
            Value::Null
        } else {
            Value::String(hermes_home.display().to_string())
        },
        "scope": scope,
        "identity_hash": scope_hash(identity),
        "metadata": {},
        "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, true),
    })
}

fn read_record(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(text).ok()
}

fn record_pid(record: &Value) -> Option<u32> {
    match record.get("pid") {
        Some(Value::Number(number)) => number.as_u64().and_then(|pid| u32::try_from(pid).ok()),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

fn record_start_time(record: &Value) -> Option<i64> {
    match record.get("start_time") {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

fn holder_is_live(record: &Value) -> bool {
    let Some(pid) = record_pid(record) else {
        return false;
    };
    if pid == 0 || pid > i32::MAX as u32 || !is_alive(pid) {
        return false;
    }
    !start_times_conflict(record_start_time(record), process_start_time(pid))
}

fn create_exclusive(path: &Path, record: &Value) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(path)?;
    if let Err(error) = handle.write_all(record.to_string().as_bytes()) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

/// Acquire `scope` for `identity` under `lock_dir`.
///
/// Re-acquiring the same live PID refreshes the record (upstream self-reacquire). A stale or
/// corrupt record is moved aside/removed and the exclusive create decides any race.
pub fn acquire_scoped_lock(
    lock_dir: &Path,
    scope: &str,
    identity: &str,
    home: Option<&Path>,
) -> Result<LockOutcome> {
    fs::create_dir_all(lock_dir)
        .with_context(|| format!("create scoped lock directory {}", lock_dir.display()))?;
    let path = scoped_lock_path(lock_dir, scope, identity);
    let record = build_record(scope, identity, home);
    let current_pid = std::process::id();

    if path.exists() {
        match read_record(&path) {
            None => {
                // Empty/invalid JSON: previous process died between create and write.
                let _ = fs::remove_file(&path);
            }
            Some(existing) => {
                let existing_pid = record_pid(&existing);
                if existing_pid == Some(current_pid) {
                    let _ = fs::write(&path, record.to_string());
                    return Ok(LockOutcome::Acquired(ScopedLockGuard {
                        path,
                        released: false,
                    }));
                }
                if holder_is_live(&existing) {
                    let pid_part = existing_pid
                        .map(|pid| format!(" (PID {pid})"))
                        .unwrap_or_default();
                    let message = format!(
                        "{scope} is already in use by another process{pid_part}. Stop the other gateway first."
                    );
                    return Ok(LockOutcome::Conflict {
                        pid: existing_pid,
                        message,
                    });
                }
                // Rename to a tombstone instead of unlink so two racing starters cannot both win.
                let stale = path.with_file_name(format!(
                    "{}.stale",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("lock")
                ));
                if fs::rename(&path, &stale).is_ok() {
                    let _ = fs::remove_file(&stale);
                }
            }
        }
    }

    match create_exclusive(&path, &record) {
        Ok(()) => Ok(LockOutcome::Acquired(ScopedLockGuard {
            path,
            released: false,
        })),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = read_record(&path).unwrap_or(Value::Null);
            let pid = record_pid(&existing);
            let pid_part = pid.map(|pid| format!(" (PID {pid})")).unwrap_or_default();
            Ok(LockOutcome::Conflict {
                pid,
                message: format!(
                    "{scope} is already in use by another process{pid_part}. Stop the other gateway first."
                ),
            })
        }
        Err(error) => Err(error).with_context(|| format!("create scoped lock {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn lock_path_hashes_the_identity_without_embedding_the_token() {
        let dir = TempDir::new().unwrap();
        let path = scoped_lock_path(dir.path(), SLACK_APP_TOKEN_SCOPE, "xapp-secret-token");
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("slack-app-token-"));
        assert!(name.ends_with(".lock"));
        assert!(!name.contains("xapp-secret-token"));
        assert_eq!(
            path,
            scoped_lock_path(dir.path(), SLACK_APP_TOKEN_SCOPE, "xapp-secret-token")
        );
        assert_ne!(
            path,
            scoped_lock_path(dir.path(), SLACK_APP_TOKEN_SCOPE, "xapp-other")
        );
    }

    #[test]
    fn acquire_reclaims_dead_and_corrupt_records_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let path = scoped_lock_path(dir.path(), SLACK_APP_TOKEN_SCOPE, "xapp-test");

        // Corrupt record is discarded and reclaimed.
        fs::write(&path, b"{not json").unwrap();
        let mut guard = match acquire_scoped_lock(
            dir.path(),
            SLACK_APP_TOKEN_SCOPE,
            "xapp-test",
            Some(dir.path()),
        )
        .unwrap()
        {
            LockOutcome::Acquired(guard) => guard,
            LockOutcome::Conflict { message, .. } => panic!("unexpected conflict: {message}"),
        };
        assert!(path.is_file());
        let record: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(record["pid"], json!(std::process::id()));
        assert!(record.to_string().find("xapp-test").is_none());
        guard.release();
        assert!(!path.exists());

        // A dead PID's record is stale and reclaimed.
        let dead = json!({
            "pid": 4_000_000,
            "start_time": 1,
            "scope": SLACK_APP_TOKEN_SCOPE,
            "identity_hash": scope_hash("xapp-test"),
        });
        fs::write(&path, dead.to_string()).unwrap();
        let guard = match acquire_scoped_lock(
            dir.path(),
            SLACK_APP_TOKEN_SCOPE,
            "xapp-test",
            Some(dir.path()),
        )
        .unwrap()
        {
            LockOutcome::Acquired(guard) => guard,
            LockOutcome::Conflict { message, .. } => panic!("unexpected conflict: {message}"),
        };
        assert!(guard.path().is_file());
        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn same_process_reacquires_and_refreshes_the_record() {
        let dir = TempDir::new().unwrap();
        let first = acquire_scoped_lock(
            dir.path(),
            SLACK_APP_TOKEN_SCOPE,
            "xapp-test",
            Some(dir.path()),
        )
        .unwrap();
        let LockOutcome::Acquired(mut first) = first else {
            panic!("first acquire failed");
        };
        let second = acquire_scoped_lock(
            dir.path(),
            SLACK_APP_TOKEN_SCOPE,
            "xapp-test",
            Some(dir.path()),
        )
        .unwrap();
        let LockOutcome::Acquired(mut second) = second else {
            panic!("same-process reacquire failed");
        };
        assert!(second.path().is_file());
        second.release();
        // The second guard's release removed the shared path; the first release must be safe.
        first.release();
    }

    #[cfg(unix)]
    #[test]
    fn live_foreign_holder_is_refused() {
        let dir = TempDir::new().unwrap();
        let path = scoped_lock_path(dir.path(), SLACK_APP_TOKEN_SCOPE, "xapp-test");
        let live_pid = 1u32;
        if !is_alive(live_pid) {
            return;
        }
        let foreign = json!({
            "pid": live_pid,
            "start_time": process_start_time(live_pid),
            "scope": SLACK_APP_TOKEN_SCOPE,
            "identity_hash": scope_hash("xapp-test"),
        });
        fs::write(&path, foreign.to_string()).unwrap();
        let outcome = acquire_scoped_lock(
            dir.path(),
            SLACK_APP_TOKEN_SCOPE,
            "xapp-test",
            Some(dir.path()),
        )
        .unwrap();
        match outcome {
            LockOutcome::Conflict { pid, message } => {
                assert_eq!(pid, Some(live_pid));
                assert!(message.contains("already in use"));
                assert!(message.contains("PID 1"));
            }
            LockOutcome::Acquired(_) => panic!("live foreign holder should conflict"),
        }
        // The existing record was left intact for the live owner.
        let preserved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(preserved["pid"], json!(live_pid));
    }
}
