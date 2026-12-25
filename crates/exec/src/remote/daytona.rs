//! The `daytona` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/daytona.py`). Preferred sandbox cwd is `/home/daytona`.

use std::sync::Arc;

use crate::remote::{SandboxBackend, SandboxPrepare, SandboxRunner, SnapshotStyle};

pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
pub const DEFAULT_CWD: &str = "/home/daytona";
pub const DEFAULT_REMOTE_HOME: &str = "/root";

#[derive(Clone, Debug, PartialEq)]
pub struct DaytonaConfig {
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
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
        }
    }
}

/// Daytona clamps requested disk to its 10 GB platform limit (`disk_gib = min(ceil(disk/1024), 10)`).
pub fn disk_limit_mb(disk_mb: u64) -> u64 {
    let gib = disk_mb.div_ceil(1024).max(1);
    gib.min(10) * 1024
}

/// Sandbox resource shape in Daytona's SDK units: cpu passes through, memory is whole GiB
/// (at least 1), disk is whole GiB capped at 10.
pub fn shaped_resources(cpu: f64, memory_mb: u64, disk_mb: u64) -> (f64, u64, u64) {
    (
        cpu,
        memory_mb.div_ceil(1024).max(1),
        disk_limit_mb(disk_mb) / 1024,
    )
}

/// Persistent lookup name and label (`hermes-<task_id>`, `hermes_task_id=<task_id>`).
pub fn sandbox_name(task_id: &str) -> String {
    format!("hermes-{task_id}")
}

/// Resolve the remote home and cwd from the SDK's `$HOME` detection (`echo $HOME`), matching
/// upstream: a non-empty absolute home becomes the remote home and `~`/`/home/daytona` cwd.
pub fn resolve_remote_home_cwd(
    detected_home: Option<&str>,
    requested_cwd: &str,
) -> (String, String) {
    let valid_home = detected_home
        .map(str::trim)
        .filter(|home| home.starts_with('/'));
    let home = valid_home.unwrap_or(DEFAULT_REMOTE_HOME).to_owned();
    let cwd = if matches!(requested_cwd, "~" | DEFAULT_CWD) && valid_home.is_some() {
        home.clone()
    } else {
        requested_cwd.to_owned()
    };
    (home, cwd)
}

pub fn backend(config: DaytonaConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let spec = SandboxPrepare {
        backend: "daytona",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: None,
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: disk_limit_mb(config.disk_mb),
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    // Daytona persistence is runner-managed (stop + named resume), not snapshot files.
    SandboxBackend::new(
        "daytona",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        None,
        SnapshotStyle::None,
    )
    .with_spec(spec)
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

    #[test]
    fn resources_labels_home_and_cwd_match_upstream_rules() {
        assert_eq!(shaped_resources(1.0, 5120, 51200), (1.0, 5, 10));
        assert_eq!(shaped_resources(2.0, 10, 10), (2.0, 1, 1));
        assert_eq!(shaped_resources(1.0, 1025, 1025), (1.0, 2, 2));
        assert_eq!(sandbox_name("default"), "hermes-default");
        assert_eq!(
            resolve_remote_home_cwd(Some("/home/daytona"), "~"),
            ("/home/daytona".into(), "/home/daytona".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(Some("/root"), "/home/daytona"),
            ("/root".into(), "/root".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(Some("/srv/home"), "/work"),
            ("/srv/home".into(), "/work".into())
        );
        assert_eq!(
            resolve_remote_home_cwd(None, "~"),
            (DEFAULT_REMOTE_HOME.into(), "~".into())
        );
        // Relative or empty home detection falls back to /root.
        assert_eq!(
            resolve_remote_home_cwd(Some("relative"), "~"),
            (DEFAULT_REMOTE_HOME.into(), "~".into())
        );
    }
}
