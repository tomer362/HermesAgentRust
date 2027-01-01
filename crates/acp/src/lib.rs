//! ACP (Agent Client Protocol) server core and client/provider seams.
//!
//! The crate speaks newline-delimited JSON-RPC 2.0 over stdio, implements the bounded
//! ACP v1 surface (`initialize`, `authenticate`, `session/new|load|resume|list|fork|prompt|cancel`,
//! `session/set_mode|set_config_option|set_model`, `session/update` streaming and
//! `session/request_permission`), and drives the existing native turn loop through the injectable
//! [`runner::AcpRunner`] seam. `fs/*` and OpenAI-shape prompt/tool-call bridges are exposed for
//! client/provider hosts.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod client;
pub mod commands;
pub mod content;
pub mod editor_mcp;
pub mod elicitation;
pub mod fs;
pub mod logging;
pub mod model_catalog;
pub mod permissions;
pub mod protocol;
pub mod provenance;
pub mod provider_client;
pub mod runner;
pub mod server;
pub mod session_config;
pub mod staging;
pub mod terminal;
pub mod updates;

pub use editor_mcp::{
    EditorMcpSelection, EditorMcpServer, ValidatedEditorMcp, validate_editor_mcp,
    validate_editor_mcp_config, validate_editor_mcp_object,
};
pub use runner::{AcpRunner, AcpTurnRequest, ProfileTurnRunner};
pub use server::{AcpServer, AcpServerConfig, RelayReplayLimits, serve_stdio};
