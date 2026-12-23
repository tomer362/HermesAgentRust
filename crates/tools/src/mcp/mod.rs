//! Bounded MCP (Model Context Protocol) client core.
//!
//! Mirrors the upstream `tools/mcp/*` discovery/registration contract at the pinned revision:
//! profile `mcp_servers` parsing with `${VAR}`/context interpolation, JSON-RPC 2.0 stdio
//! framing with bounded frames and timeouts, Streamable HTTP and legacy HTTP+SSE transports,
//! OAuth token storage/refresh, TLS client certificates, proxy bypass/options, URL/header
//! fail-closed validation, reconnect/retry policy, `initialize` / `tools/list` pagination /
//! `tools/call`, resources/prompts discovery and utility tools, server notification refresh,
//! injectable sampling/elicitation handlers, interactive OAuth (PKCE loopback, DCR, device flow),
//! schema caching, a bounded multi-server supervisor and the shared per-profile connections that
//! CLI, gateway, RPC and cron sessions draw their tools from.

pub mod cache;
pub mod client;
pub mod config;
pub mod content;
pub mod interactive;
pub mod oauth;
pub mod registry;
pub mod schema;
pub mod session;
pub mod supervisor;
pub mod transport;

#[cfg(test)]
mod tests;

pub use cache::{
    CACHE_FILENAME, cache_path, config_fingerprint, get_cached_entry, tools_from_cache_entry,
    utility_tools_from_cache_entry, write_cache_entry,
};
pub use client::{
    ClientOptions, InitializeResult, ListedPrompt, ListedResource, ListedTool, MAX_FRAME_BYTES,
    MAX_LIST_PAGES, McpClient, McpError, McpNotification, PROTOCOL_VERSION, PromptArgument,
    PromptGetResult, ReconnectPolicy, ResourceReadResult, ToolsListMeta, UtilityKind,
    build_safe_env, resolve_command,
};
pub use config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_TOOL_TIMEOUT_SECS, LifecycleConfig, OAuthConfig,
    ServerConfig, ToolFilter, TrustTier, load_servers, parse_servers, parse_servers_with,
    parse_servers_with_profile, render_text, try_load_servers,
};
pub use content::{CallToolResult, sanitize_error, tool_error_json};
pub use interactive::{
    AsyncFnSamplingHandler, ElicitationAction, ElicitationHandler, ElicitationRequest,
    ElicitationResponse, FnElicitationHandler, FnSamplingHandler, InteractiveMetrics,
    SafeElicitationPolicy, SamplingHandler, SamplingRequest, SamplingResponse,
    ScriptedSamplingHandler, format_elicitation_summary, safe_consent_content,
    validate_sampling_response,
};
pub use oauth::{
    AuthorizationPrompt, AuthorizationPromptFn, DEVICE_GRANT, DevicePrompt, DevicePromptFn,
    HermesTokenStorage, LoginFlow, LoginOutcome, OAuthToken, TokenStorage, access_token,
    discover_metadata, login_authorization_code, login_device, pkce_s256, redact_url,
    safe_filename,
};
pub use registry::{McpServerConnection, McpTool, McpToolSet, builtin_tool_names};
pub use schema::{
    AdaptedTool, adapt_server_tools, adapt_tool, adapt_utility_tool, normalize_input_schema,
    utility_tool_specs,
};
pub use session::{McpSelection, SessionTools, server_name, session_tools, shutdown_sessions};
pub use supervisor::{
    McpSupervisor, SupervisedServer, SupervisedServerSnapshot, SupervisorState,
    supervised_from_client,
};
pub use transport::{
    HttpTransport, MAX_HTTP_BODY_BYTES, RemoteTransport, is_streamable_http_rejection,
    proxy_for_url, validate_remote_url,
};
