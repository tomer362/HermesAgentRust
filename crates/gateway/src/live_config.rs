//! Live profile platform-config watch (upstream `gateway/platforms/_shared.py`
//! `refresh_live_gate_extra` / `gate_config_version` / `mark_live_gate_baseline`).
//!
//! Adapters copy their gate lists and per-channel prompts at connect time. This watcher polls the
//! owning profile's `config.yaml` file identity (a cheap stat; unchanged config costs no parse),
//! reloads the merged platform `extra` block through [`GatewaySettings::load`] when it changes,
//! and keeps the last good snapshot on a malformed/unreadable edit. A failed version is still
//! retried on the next poll (a transient read error must not leave a revoked allowlist entry
//! authorized), while the failure notice is reported once per version.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::settings::GatewaySettings;

/// File identity for `config.yaml` (length + modification time, plus inode/ctime on Unix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub len: u64,
    pub modified_nanos: Option<u128>,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(unix)]
    pub ctime_secs: i64,
    #[cfg(unix)]
    pub ctime_nanos: i64,
}

impl FileVersion {
    /// Stat *path*; `None` when the file is absent or unreadable.
    pub fn of_path(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified_nanos = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: metadata.len(),
                modified_nanos,
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime_secs: metadata.ctime(),
                ctime_nanos: metadata.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: metadata.len(),
                modified_nanos,
            })
        }
    }
}

/// Result of polling the watched config file.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveConfigPoll {
    /// The config file identity is unchanged (or matches the already-loaded snapshot).
    Unchanged,
    /// The profile config parsed; the platform's `extra` map is the new snapshot.
    Reloaded(BTreeMap<String, Value>),
    /// The file changed but could not be loaded; callers keep their last good gates.
    /// `first_time` is true only for the first failed poll of this file version.
    Failed { error: String, first_time: bool },
}

/// Read one platform's merged `extra` block from a profile's `config.yaml`.
///
/// Runs the real strict config parse (the env-only fallback is never used), so a YAML stage that
/// fails keeps the adapter's last good lists instead of dropping them.
pub fn load_platform_extra(root: &Path, platform: &str) -> Result<BTreeMap<String, Value>, String> {
    let settings = GatewaySettings::load(root, &|_| None).map_err(|error| format!("{error:#}"))?;
    Ok(settings
        .platform(platform)
        .map(|config| config.extra.clone())
        .unwrap_or_default())
}

/// Profile-scoped `config.yaml` watcher for one platform's gate extra.
#[derive(Debug, Clone)]
pub struct LiveConfigWatch {
    root: PathBuf,
    platform: String,
    /// `None` = baseline not recorded yet, `Some(version)` = last version seen.
    baseline: Option<Option<FileVersion>>,
    failed_version: Option<Option<FileVersion>>,
    loaded: BTreeMap<String, Value>,
}

impl LiveConfigWatch {
    /// Create a watcher whose baseline is the current file identity of `<root>/config.yaml`.
    pub fn new(
        root: impl Into<PathBuf>,
        platform: impl Into<String>,
        initial_extra: BTreeMap<String, Value>,
    ) -> Self {
        let root = root.into();
        let version = FileVersion::of_path(&root.join("config.yaml"));
        Self {
            root,
            platform: platform.into(),
            baseline: Some(version),
            failed_version: None,
            loaded: initial_extra,
        }
    }

    /// Last successfully loaded platform `extra`.
    pub fn extra(&self) -> &BTreeMap<String, Value> {
        &self.loaded
    }

    /// Poll the profile config file, reloading only when its identity changed.
    pub fn poll(&mut self) -> LiveConfigPoll {
        let version = FileVersion::of_path(&self.root.join("config.yaml"));
        if self.baseline.as_ref() == Some(&version) {
            return LiveConfigPoll::Unchanged;
        }
        let loaded = load_platform_extra(&self.root, &self.platform);
        self.apply_poll(version, loaded)
    }

    /// Deterministic seam: apply an explicit file version and loader result. Tests use this to
    /// drive transient failures and unchanged versions without relying on filesystem clocks.
    pub fn poll_with(
        &mut self,
        version: Option<FileVersion>,
        loaded: Result<BTreeMap<String, Value>, String>,
    ) -> LiveConfigPoll {
        if self.baseline.as_ref() == Some(&version) {
            return LiveConfigPoll::Unchanged;
        }
        self.apply_poll(version, loaded)
    }

    fn apply_poll(
        &mut self,
        version: Option<FileVersion>,
        loaded: Result<BTreeMap<String, Value>, String>,
    ) -> LiveConfigPoll {
        match loaded {
            Ok(extra) => {
                self.baseline = Some(version);
                self.failed_version = None;
                self.loaded = extra.clone();
                LiveConfigPoll::Reloaded(extra)
            }
            Err(error) => {
                // Keep the previous baseline (and loaded extra), so the same edit is retried on the
                // next poll; suppress the duplicate warning for that version only.
                let first_time = self.failed_version.as_ref() != Some(&version);
                self.failed_version = Some(version);
                LiveConfigPoll::Failed { error, first_time }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_config(root: &Path, body: &str) {
        std::fs::write(root.join("config.yaml"), body).unwrap();
    }

    #[test]
    fn reloads_changed_platform_extra_and_ignores_unchanged_file() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            dir.path(),
            "platforms:\n  discord:\n    allowed_roles: ['2']\n",
        );
        let mut watch = LiveConfigWatch::new(dir.path(), "discord", BTreeMap::new());
        assert_eq!(watch.poll(), LiveConfigPoll::Unchanged);

        write_config(
            dir.path(),
            "platforms:\n  discord:\n    allowed_roles: ['9']\n    channel_prompts:\n      '1': hi\n",
        );
        match watch.poll() {
            LiveConfigPoll::Reloaded(extra) => {
                assert_eq!(extra.get("allowed_roles"), Some(&json!(["9"])));
                assert_eq!(extra["channel_prompts"]["1"], json!("hi"));
            }
            other => panic!("expected reload, got {other:?}"),
        }
        assert_eq!(watch.extra().get("allowed_roles"), Some(&json!(["9"])));
        assert_eq!(watch.poll(), LiveConfigPoll::Unchanged);
    }

    #[test]
    fn malformed_edit_keeps_last_good_and_retries_same_version() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            dir.path(),
            "platforms:\n  discord:\n    allowed_roles: ['2']\n",
        );
        let mut watch = LiveConfigWatch::new(dir.path(), "discord", BTreeMap::new());
        write_config(dir.path(), "platforms: [not valid yaml\n");
        match watch.poll() {
            LiveConfigPoll::Failed {
                first_time: true, ..
            } => {}
            other => panic!("expected first failure, got {other:?}"),
        }
        // Same broken version: still retried, but the notice is not repeated.
        match watch.poll() {
            LiveConfigPoll::Failed {
                first_time: false, ..
            } => {}
            other => panic!("expected repeat failure without notice, got {other:?}"),
        }
        assert!(watch.extra().is_empty());
        // The next good save (different length) applies.
        write_config(
            dir.path(),
            "platforms:\n  discord:\n    allowed_roles: ['9']\n    enabled: true\n",
        );
        match watch.poll() {
            LiveConfigPoll::Reloaded(extra) => {
                assert_eq!(extra.get("allowed_roles"), Some(&json!(["9"])));
            }
            other => panic!("expected reload after fix, got {other:?}"),
        }
    }

    #[test]
    fn injectable_poll_retries_after_transient_failure_without_new_edit() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "platforms: {}\n");
        std::fs::write(dir.path().join("other.txt"), "different file version").unwrap();
        let version = FileVersion::of_path(&dir.path().join("other.txt"));
        assert!(version.is_some());
        let mut watch = LiveConfigWatch::new(dir.path(), "discord", BTreeMap::new());
        assert!(matches!(
            watch.poll_with(version.clone(), Err("read failed".into())),
            LiveConfigPoll::Failed {
                first_time: true,
                ..
            }
        ));
        // Same failed version is retried (the caller keeps last good gates) and succeeds once
        // the transient read error clears.
        let loaded = BTreeMap::from([("allowed_users".to_owned(), json!(["7"]))]);
        match watch.poll_with(version.clone(), Ok(loaded)) {
            LiveConfigPoll::Reloaded(extra) => assert_eq!(extra["allowed_users"], json!(["7"])),
            other => panic!("expected reload, got {other:?}"),
        }
        assert_eq!(
            watch.poll_with(version, Err("ignored".into())),
            LiveConfigPoll::Unchanged
        );
    }

    #[test]
    fn missing_platform_block_clears_extra_keys_like_upstream() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            dir.path(),
            "platforms:\n  discord:\n    allowed_roles: ['2']\n",
        );
        let mut watch = LiveConfigWatch::new(dir.path(), "discord", BTreeMap::new());
        write_config(dir.path(), "gateway:\n  group_sessions_per_user: true\n");
        match watch.poll() {
            LiveConfigPoll::Reloaded(extra) => assert!(extra.is_empty()),
            other => panic!("expected empty reload, got {other:?}"),
        }
    }
}
