//! LSP semantic diagnostics, ported from upstream `agent/lsp/*`.

pub mod client;
pub mod install;
pub mod managed_node;
pub mod protocol;
pub mod reporter;
pub mod servers;
pub mod service;
pub mod workspace;

pub use client::LspClient;
pub use protocol::{RpcError, classify_message, read_message, write_message};
pub use reporter::{format_diagnostic, format_lsp_block, report_for_file, truncate};
pub use servers::{LspConfig, ServerConfig, ServerDef, load_lsp_config};
pub use service::{DiagnosticsOutcome, LineShift, LspService, shift_baseline};
pub use workspace::{
    find_git_worktree, is_inside_workspace, is_trusted_workspace, nearest_root, normalize_path,
    operator_workspace_roots, resolve_workspace_for_file,
};

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

/// Build a service from the selected profile's config (or the active
/// `HERMES_HOME` when no profile is given).
pub fn service_for(profile: Option<&Path>) -> Arc<LspService> {
    LspService::for_profile(profile)
}
