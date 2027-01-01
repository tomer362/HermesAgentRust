//! Filesystem checkpoints (`agent/checkpoints/`): a shared git-backed checkpoint store,
//! `/rollback` listing/restore helpers with hand-edit preservation, undo rollback hints, and
//! profile-rename rekeying.
//!
//! The store layout matches the existing `hermes checkpoints` maintenance commands:
//! `<profile>/checkpoints/store` (bare git), `refs/hermes/<hash16>`,
//! `projects/<hash16>.json`, `indexes/<hash16>`, `ledgers/<hash16>.json`, `info/exclude`, the
//! `.<base>.lock` cross-process lock and `.gc-pending` marker. Session/turn metadata is
//! recorded under `refs/hermes-meta/<project-hash>/<session-hash>/<turn>` and is cleaned up by
//! `hermes checkpoints prune` alongside the project ref.
//!
//! See `docs/parity/CHECKPOINTS_ROLLBACK_PARITY.md`.

mod git;
pub mod maintenance;
pub mod manager;
pub mod profile_rename;
mod pruner;
pub mod refs;
pub mod undo_hint;

#[cfg(test)]
mod tests;

use hermes_runtime::clock::Clock;

pub use maintenance::{
    AutoPruneOutcome, PruneReport, auto_prune_from_config, checkpoint_base,
    checkpoint_footprint_notice, checkpoint_footprint_notice_from_config, clear_all, clear_legacy,
    maybe_auto_prune_checkpoints, prune_checkpoints, prune_checkpoints_with_clock,
};
pub use manager::{
    CheckpointEntry, CheckpointManager, DEFAULT_EXCLUDES, DiffResult, META_REFS_PREFIX,
    PROJECTS_DIRNAME, REFS_PREFIX, RestoreResult, STORE_DIRNAME, TAKEN_AT_TRAILER,
    format_checkpoint_list, normalize_path, project_hash,
};
pub use profile_rename::{MigrationReport, migrate_profile_checkpoint_projects};
pub use refs::resolve_checkpoint_ref;
pub use undo_hint::{
    UndoMessageStamp, UndoRollbackHint, checkpoint_taken_at, format_undo_rollback_hint,
    rollback_rewinds_newest_turn, session_metadata_ref, undo_changed_files, undo_hint_payload,
    undo_span_start,
};

/// Parsed `checkpoints:` configuration (`CheckpointsConfig` defaults + legacy bool form).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckpointSettings {
    pub enabled: bool,
    pub max_snapshots: usize,
    pub max_total_size_mb: usize,
    pub max_file_size_mb: usize,
    pub auto_prune: bool,
    pub retention_days: i64,
    pub min_interval_hours: i64,
}

impl Default for CheckpointSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_snapshots: 20,
            max_total_size_mb: 500,
            max_file_size_mb: 10,
            auto_prune: true,
            retention_days: 7,
            min_interval_hours: 24,
        }
    }
}

impl CheckpointSettings {
    /// Read the `checkpoints:` section from raw `config.yaml` text. A legacy
    /// `checkpoints: true|false` boolean keeps working, as upstream's TUI/CLI config loaders
    /// accept it; a mapping uses the generated defaults when fields are absent.
    pub fn from_source(source: &str) -> Self {
        let raw = hermes_config::document::parse_document(source)
            .ok()
            .and_then(|document| document.get("checkpoints").cloned());
        match raw {
            Some(serde_json::Value::Bool(enabled)) => Self {
                enabled,
                ..Self::default()
            },
            _ => {
                let Ok(config) = hermes_config::schema::Config::parse(source) else {
                    return Self::default();
                };
                let checkpoints = config.checkpoints;
                Self {
                    enabled: checkpoints.enabled,
                    max_snapshots: usize::try_from(checkpoints.max_snapshots.max(1)).unwrap_or(20),
                    max_total_size_mb: usize::try_from(checkpoints.max_total_size_mb.max(0))
                        .unwrap_or(500),
                    max_file_size_mb: usize::try_from(checkpoints.max_file_size_mb.max(0))
                        .unwrap_or(10),
                    auto_prune: checkpoints.auto_prune,
                    retention_days: checkpoints.retention_days,
                    min_interval_hours: checkpoints.min_interval_hours,
                }
            }
        }
    }
}

/// Backends whose file paths belong to a container, not this host (`_CONTAINER_BACKENDS`).
const CONTAINER_BACKENDS: [&str; 4] = ["docker", "modal", "daytona", "vercel_sandbox"];

/// `CheckpointManager.unsupported_backend_reason`: host checkpoints are off limits for a
/// container-backed session whose file paths live in the sandbox.
pub fn unsupported_backend_reason(terminal_backend: &str) -> Option<String> {
    let backend = terminal_backend.trim().to_ascii_lowercase();
    CONTAINER_BACKENDS.contains(&backend.as_str()).then(|| {
        format!(
            "Checkpoints are not taken for terminal.backend={backend}: file paths belong to the container, not this host."
        )
    })
}

/// Read `terminal.backend` from raw config source and return its container refusal, if any.
pub fn unsupported_backend_reason_from_config(config_source: &str) -> Option<String> {
    let backend = hermes_config::document::parse_document(config_source)
        .ok()
        .and_then(|document| {
            document
                .get("terminal")
                .and_then(|terminal| terminal.get("backend"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "local".to_owned());
    unsupported_backend_reason(&backend)
}

/// Upstream `_is_destructive_command`: heuristic for terminal commands that modify/delete files,
/// so the dispatcher takes a pre-tool checkpoint before them.
pub fn is_destructive_command(command: &str) -> bool {
    use std::sync::LazyLock;
    static DESTRUCTIVE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|\s|&&|\|\||;|`)(?:rm\s|rmdir\s|cp\s|install\s|mv\s|sed\s+-i|truncate\s|dd\s|shred\s|git\s+(?:reset|clean|checkout)\s)",
        )
        .expect("valid destructive-command pattern")
    });
    static REDIRECT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[^>]>[^>]|^>[^>]").expect("valid redirect pattern"));
    !command.is_empty() && (DESTRUCTIVE.is_match(command) || REDIRECT.is_match(command))
}

/// Test/host helper: wrap a manager behind an injectable clock.
pub fn with_clock(
    manager: CheckpointManager,
    clock: std::sync::Arc<dyn Clock>,
) -> CheckpointManager {
    manager.with_clock(clock)
}
