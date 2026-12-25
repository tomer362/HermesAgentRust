//! The `modal` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/modal.py`). Direct vs managed selection is resolved by
//! `requirements::resolve_modal_backend_state`; the SDK itself is not bundled.

use std::path::PathBuf;
use std::sync::Arc;

use crate::remote::snapshots::SnapshotStore;
use crate::remote::{SandboxBackend, SandboxPrepare, SandboxRunner, SnapshotStyle};

pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";

#[derive(Clone, Debug, PartialEq)]
pub struct ModalConfig {
    pub image: String,
    pub cwd: String,
    pub modal_mode: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    /// Snapshot store file (`modal_snapshots.json`); None disables persistence.
    pub snapshot_store: Option<PathBuf>,
}

impl Default for ModalConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.to_owned(),
            cwd: "/root".to_owned(),
            modal_mode: "auto".to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

/// Build a Modal backend over an injected runner (real SDK adapter or test fake).
pub fn backend(config: ModalConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    let spec = SandboxPrepare {
        backend: "modal",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: None,
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: config.disk_mb,
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    SandboxBackend::new(
        "modal",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        snapshots,
        SnapshotStyle::Modal,
    )
    .with_spec(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream_modal_environment() {
        let config = ModalConfig::default();
        assert_eq!(config.image, DEFAULT_IMAGE);
        assert_eq!(config.cwd, "/root");
        assert_eq!(config.modal_mode, "auto");
        assert!(config.persistent_filesystem);
    }
}
