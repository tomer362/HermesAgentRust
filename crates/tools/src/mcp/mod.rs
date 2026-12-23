//! Bounded MCP (Model Context Protocol) client core.
//!
//! Mirrors the upstream `tools/mcp/*` discovery/registration contract at the pinned revision:
//! profile `mcp_servers` parsing with `${VAR}`/context interpolation, JSON-RPC 2.0 stdio
//! framing with bounded frames and timeouts, Streamable HTTP and legacy HTTP+SSE transports,
//! OAuth token storage/refresh, TLS client certificates, proxy bypass/options, URL/header
//! fail-closed validation, reconnect/retry policy, `initialize` / `tools/list` pagination /
//! `tools/call`, schema normalization and name collision handling, result rendering and
//! adapter types that plug into the tool dispatcher. Interactive OAuth login/DCR, sampling/
//! elicitation, utility resource/prompt tools, schema caching and long-lived background
//! multi-server supervision are intentionally outside this bounded core.

pub mod client;
pub mod config;
pub mod content;
pub mod oauth;
pub mod registry;
pub mod schema;
pub mod transport;

#[cfg(test)]
mod tests;

pub use client::{
    InitializeResult, ListedTool, MAX_FRAME_BYTES, MAX_LIST_PAGES, McpClient, McpError,
    PROTOCOL_VERSION, ReconnectPolicy, build_safe_env, resolve_command,
};
pub use config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_TOOL_TIMEOUT_SECS, LifecycleConfig, OAuthConfig,
    ServerConfig, ToolFilter, TrustTier, load_servers, parse_servers, parse_servers_with,
    parse_servers_with_profile, render_text, try_load_servers,
};
pub use content::{CallToolResult, sanitize_error, tool_error_json};
pub use oauth::{
    HermesTokenStorage, OAuthToken, TokenStorage, access_token, redact_url, safe_filename,
};
pub use registry::{McpServerConnection, McpTool, McpToolSet, builtin_tool_names};
pub use schema::{AdaptedTool, adapt_server_tools, adapt_tool, normalize_input_schema};
pub use transport::{
    HttpTransport, MAX_HTTP_BODY_BYTES, RemoteTransport, is_streamable_http_rejection,
    proxy_for_url, validate_remote_url,
};
