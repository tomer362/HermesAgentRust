//! The `daytona` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/daytona.py`). Preferred sandbox cwd is `/home/daytona`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::remote::snapshots::SnapshotStore;
use crate::remote::{SandboxBackend, SandboxRunner, SnapshotStyle};

pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
pub const DEFAULT_CWD: &str = "/home/daytona";

#[derive(Clone, Debug, PartialEq)]
pub struct DaytonaConfig {
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    pub snapshot_store: Option<PathBuf>,
}

impl Default for DaytonaConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 10240,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

/// Daytona clamps requested disk to its 10 GB platform limit (`disk_gib = min(ceil(disk/1024), 10)`).
pub fn disk_limit_mb(disk_mb: u64) -> u64 {
    let gib = disk_mb.div_ceil(1024).max(1);
    gib.min(10) * 1024
}

pub fn backend(config: DaytonaConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    SandboxBackend::new(
        "daytona",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        snapshots,
        SnapshotStyle::Vercel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_is_capped_to_ten_gb_and_cwd_defaults() {
        assert_eq!(disk_limit_mb(5120), 5120);
        assert_eq!(disk_limit_mb(51200), 10240);
        assert_eq!(disk_limit_mb(10), 1024);
        let config = DaytonaConfig::default();
        assert_eq!(config.cwd, "/home/daytona");
        assert_eq!(config.image, DEFAULT_IMAGE);
    }
}
