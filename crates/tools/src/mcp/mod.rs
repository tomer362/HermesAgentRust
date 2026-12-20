//! Bounded stdio MCP (Model Context Protocol) client core.
//!
//! Mirrors the upstream `tools/mcp/*` discovery/registration contract at the pinned revision:
//! profile `mcp_servers` parsing with `${VAR}`/context interpolation, JSON-RPC 2.0 stdio
//! framing with bounded frames and timeouts, `initialize` / `tools/list` pagination /
//! `tools/call`, schema normalization and name collision handling, result rendering and
//! adapter types that plug into the tool dispatcher. HTTP/SSE, OAuth, sampling/elicitation,
//! utility resource/prompt tools, schema caching and background reconnects are intentionally
//! outside this bounded core.

pub mod client;
pub mod config;
pub mod content;
pub mod registry;
pub mod schema;

#[cfg(test)]
mod tests;

pub use client::{
    InitializeResult, ListedTool, MAX_FRAME_BYTES, MAX_LIST_PAGES, McpClient, McpError,
    PROTOCOL_VERSION, build_safe_env, resolve_command,
};
pub use config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_TOOL_TIMEOUT_SECS, ServerConfig, ToolFilter, TrustTier,
    load_servers, parse_servers, parse_servers_with, render_text,
};
pub use content::{CallToolResult, sanitize_error, tool_error_json};
pub use registry::{McpServerConnection, McpTool, McpToolSet, builtin_tool_names};
pub use schema::{AdaptedTool, adapt_server_tools, adapt_tool, normalize_input_schema};
