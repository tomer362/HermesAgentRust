//! The `vercel_sandbox` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/vercel_sandbox.py`).

use std::path::PathBuf;
use std::sync::Arc;

use crate::remote::snapshots::SnapshotStore;
use crate::remote::{SandboxBackend, SandboxRunner, SnapshotStyle};

pub const DEFAULT_CWD: &str = "/vercel/sandbox";
pub const DEFAULT_IMAGE: &str = "vercel/sandbox/universal:latest";
pub const DEFAULT_DISK_MB: u64 = 51200;
pub const SUPPORTED_RUNTIMES: [&str; 3] = ["node24", "node22", "python3.13"];

#[derive(Clone, Debug, PartialEq)]
pub struct VercelConfig {
    pub runtime: String,
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    pub snapshot_store: Option<PathBuf>,
}

impl Default for VercelConfig {
    fn default() -> Self {
        Self {
            runtime: String::new(),
            image: DEFAULT_IMAGE.to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: DEFAULT_DISK_MB,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

pub fn is_supported_runtime(runtime: &str) -> bool {
    let runtime = runtime.trim();
    runtime.is_empty() || SUPPORTED_RUNTIMES.contains(&runtime)
}

/// Vercel rejects runtime and image together: a pinned runtime wins and drops the image.
pub fn create_kwargs(config: &VercelConfig) -> (Option<String>, Option<String>) {
    let runtime = config.runtime.trim();
    if runtime.is_empty() {
        (None, Some(config.image.clone()))
    } else {
        (Some(runtime.to_owned()), None)
    }
}

pub fn backend(config: VercelConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    SandboxBackend::new(
        "vercel_sandbox",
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
    fn runtime_and_image_rules_match_upstream() {
        assert!(is_supported_runtime(""));
        assert!(is_supported_runtime("  "));
        assert!(is_supported_runtime("node24"));
        assert!(is_supported_runtime("python3.13"));
        assert!(!is_supported_runtime("node20"));
        let mut config = VercelConfig::default();
        assert_eq!(create_kwargs(&config), (None, Some(DEFAULT_IMAGE.into())));
        config.runtime = "node22".into();
        assert_eq!(create_kwargs(&config), (Some("node22".into()), None));
        assert_eq!(config.cwd, "/vercel/sandbox");
    }
}
