//! Disk-durable per-session working directory records.
//!
//! The terminal tool's in-memory session-cwd map covers tool-set rebuilds within one host
//! process; these small 0600 JSON records under `<profile>/cache/terminal/session-cwd/` let
//! `/resume` and a fresh host process reopen the session's last cwd (including a remote cd).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Records older than seven days are pruned opportunistically on save.
pub const SESSION_CWD_MAX_AGE_SECONDS: u64 = 7 * 86400;

#[derive(Clone, Debug)]
pub struct SessionCwdStore {
    directory: PathBuf,
}

impl SessionCwdStore {
    pub fn for_profile(profile: &Path) -> Self {
        Self {
            directory: profile.join("cache").join("terminal").join("session-cwd"),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn path_for(&self, session_key: &str) -> PathBuf {
        let digest = Sha256::digest(session_key.as_bytes());
        let hash: String = digest
            .iter()
            .take(12)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.directory.join(format!("cwd-{hash}.json"))
    }

    /// Load the recorded cwd for `session_key`; mismatched/corrupt/non-regular records are ignored.
    pub fn load(&self, session_key: &str) -> Option<PathBuf> {
        if session_key.is_empty() {
            return None;
        }
        let path = self.path_for(session_key);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        let text = fs::read_to_string(&path).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        if value.get("session_key").and_then(Value::as_str) != Some(session_key) {
            return None;
        }
        let cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())?;
        Some(PathBuf::from(cwd))
    }

    /// Atomically persist `session_key -> cwd` with owner-only permissions.
    pub fn save(&self, session_key: &str, cwd: &Path) -> io::Result<()> {
        if session_key.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&self.directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.directory, fs::Permissions::from_mode(0o700));
        }
        self.prune_old(SystemTime::now());
        let path = self.path_for(session_key);
        let body = serde_json::to_vec(&json!({
            "session_key": session_key,
            "cwd": cwd.display().to_string(),
        }))
        .map_err(io::Error::other)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory)?;
        temporary.write_all(&body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        temporary.persist(&path).map_err(|error| error.error)?;
        Ok(())
    }

    pub fn clear(&self, session_key: &str) {
        if session_key.is_empty() {
            return;
        }
        let _ = fs::remove_file(self.path_for(session_key));
    }

    /// Remove `cwd-*.json` records older than [`SESSION_CWD_MAX_AGE_SECONDS`].
    pub fn prune_old(&self, now: SystemTime) -> usize {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("cwd-") || !name.ends_with(".json") {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            if now
                .duration_since(modified)
                .is_ok_and(|age| age.as_secs() > SESSION_CWD_MAX_AGE_SECONDS)
                && fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_clear_round_trips_and_scopes_by_session_key() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let store = SessionCwdStore::for_profile(&profile);
        assert_eq!(store.load("sess-a"), None);
        store.save("sess-a", Path::new("/remote/sub")).unwrap();
        store.save("sess-b", Path::new("/other")).unwrap();
        assert_eq!(store.load("sess-a"), Some(PathBuf::from("/remote/sub")));
        assert_eq!(store.load("sess-b"), Some(PathBuf::from("/other")));
        assert_eq!(store.load("sess-c"), None);
        assert_eq!(store.load(""), None);
        store.clear("sess-a");
        assert_eq!(store.load("sess-a"), None);
        assert_eq!(store.load("sess-b"), Some(PathBuf::from("/other")));
    }

    #[cfg(unix)]
    #[test]
    fn records_are_private_and_corrupt_or_symlink_files_are_ignored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let store = SessionCwdStore::for_profile(&profile);
        store.save("sess", Path::new("/remote")).unwrap();
        let directory_mode = fs::metadata(store.directory())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(directory_mode, 0o700);
        let path = store.path_for("sess");
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        fs::write(&path, "{bad").unwrap();
        assert_eq!(store.load("sess"), None);

        // A symlink planted at the record path is never read as a real cwd record.
        fs::remove_file(&path).unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, r#"{"session_key":"sess","cwd":"/evil"}"#).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(store.load("sess"), None);
    }

    #[test]
    fn mismatched_session_key_is_rejected_and_old_records_prune() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let store = SessionCwdStore::for_profile(&profile);
        store.save("sess", Path::new("/remote")).unwrap();
        assert_eq!(store.load("sess"), Some(PathBuf::from("/remote")));
        // Replace the body with another session key under this file's hash.
        let path = store.path_for("sess");
        fs::write(&path, r#"{"session_key":"other","cwd":"/stolen"}"#).unwrap();
        assert_eq!(store.load("sess"), None);

        let old_time = SystemTime::now() - std::time::Duration::from_secs(
            SESSION_CWD_MAX_AGE_SECONDS + 60,
        );
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        assert_eq!(store.prune_old(SystemTime::now()), 1);
        assert!(!path.exists());
    }
}
