//! Bounded MCP (Model Context Protocol) client core.
//!
//! Mirrors the upstream `tools/mcp/*` discovery/registration contract at the pinned revision:
//! profile `mcp_servers` parsing with `${VAR}`/context interpolation, JSON-RPC 2.0 stdio
//! framing with bounded frames and timeouts, Streamable HTTP and legacy HTTP+SSE transports,
//! OAuth token storage/refresh, TLS client certificates, proxy bypass/options, URL/header
//! fail-closed validation, reconnect/retry policy, `initialize` / `tools/list` pagination /
//! `tools/call`, resources/prompts discovery and utility tools, server notification refresh,
//! injectable sampling/elicitation handlers, interactive OAuth (PKCE loopback, DCR, device flow,
//! session-backed flow registry, refresh fence/quarantine), schema caching, preset/catalog
//! manifests, an injectable frame-transport seam with an in-memory fake server, a bounded
//! multi-server supervisor and the shared per-profile connections that CLI, gateway, RPC and
//! cron sessions draw their tools from.

pub mod audit;
pub mod blob_cache;
pub mod cache;
pub mod catalog;
pub mod catalog_install;
pub mod cimd;
pub mod cimd_watch;
pub mod client;
pub mod config;
pub mod connector;
pub mod content;
pub mod elicitation_form;
pub mod elicitation_retry;
pub mod events;
pub mod host;
pub mod identity;
pub mod inbound;
pub mod interactive;
pub mod interactive_session;
pub mod lazy;
pub mod manage;
pub mod oauth;
pub mod oauth_flow_store;
pub mod oauth_lease;
pub mod oauth_session;
pub mod ownership;
pub mod port_lease;
pub mod protocol;
pub mod registry;
pub mod response_cache;
pub mod sampling;
pub mod schema;
pub mod security;
pub mod session;
pub mod snapshot_delivery;
pub mod snapshot_hub;
pub mod supervisor;
pub mod transport;
pub mod url_elicitation;

#[cfg(test)]
mod tests;

pub use blob_cache::{
    BlobKind, CACHE_AUDIO_SUBDIR, CACHE_DOCUMENTS_SUBDIR, CACHE_IMAGES_SUBDIR, CachedBlob,
    FileBlobCache, McpBlobCache, MemoryBlobCache,
};
pub use cache::{
    CACHE_FILENAME, cache_path, config_fingerprint, get_cached_entry, tools_from_cache_entry,
    utility_tools_from_cache_entry, write_cache_entry,
};
pub use catalog::{
    AuthSpec, CatalogDiagnostic, CatalogEntry, CatalogError, DiagnosticKind, EnvVarSpec,
    InstallSpec, Preset, SuggestSpec, ToolsSpec, TransportKind, TransportSpec, build_server_config,
    builtin_presets, catalog_diagnostics, catalog_root, default_tools_filter, env_key_for_server,
    find_preset, get_entry, get_entry_in, inline_env_value, list_catalog, list_catalog_in,
    parse_manifest,
};
pub use catalog_install::{
    CatalogInstallSeam, CommandOutcome, MCP_INSTALLS_DIR, SystemCatalogInstallSeam,
    find_executable, git_install_entry, install_dir, install_root, is_sha_ref,
};
pub use cimd::{
    CIMD_CHECKOUT_DOCUMENT_PATH, CIMD_CLIENT_NAME, CIMD_CLIENT_URI, CIMD_HOSTING_PATH,
    CIMD_LOGO_URI, CIMD_PROFILE_DIR, CIMD_REDIRECT_HOSTS, CimdDocument, CimdDocumentPublisher,
    CimdHostResponse, CimdPublishReceipt, FileCimdPublisher, MemoryCimdPublisher,
    cimd_redirect_uris, load_checkout_default_document, load_profile_document, profile_cimd_path,
    profile_document_for_config, publish_profile_document, publish_profile_document_for_config,
    resolve_default_document, serve_cimd_document,
};
pub use cimd_watch::{
    CimdConfigWatch, CimdRebindOutcome, CimdWatchPoll, reconcile_profile_cimd_document,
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
pub use connector::{
    BackgroundConnectorFlows, BackgroundDeviceFlows, ConnectorDeviceFlowStarter,
    ConnectorFlowStarter, ConnectorOutcome, ConnectorProbe, ConnectorProbeResult, DeviceFlowStart,
    McpConnectorRuntime, RealMcpConnector, SystemConnectorProbe, connector_flow_registry,
    discovering_approval,
};
pub use content::{
    CallToolResult, MCP_MEDIA_MAX_B64_CHARS, MCP_MEDIA_MAX_BYTES, ValidatedMedia, base_media_mime,
    decode_media_block, sanitize_error, tool_error_json, validate_media_block,
    validate_resource_blob,
};
pub use elicitation_form::{
    ElicitationConfig, FieldKind, FormField, FormOutcome, MAX_CHOICES, MAX_QUESTIONS, MAX_REASKS,
    ask_form, coerce_answer, parse_form,
};
pub use elicitation_retry::{
    MAX_REQUIRED_URL_ELICITATIONS, MAX_URL_ELICITATION_RETRIES, URL_ELICITATION_COMPLETION_TIMEOUT,
    URL_ELICITATION_REQUIRED, UrlElicitationRequirement, fulfill_required_url_elicitations,
    is_url_elicitation_required, parse_url_elicitation_required, sanitized_url_elicitation_error,
};
pub use events::{
    EventConsentRequest, EventsConsentHandler, FnEventsConsent, callback_base, new_webhook_secret,
    refresh_due_at, refresh_server_subscriptions, refresh_sleep_seconds, route_name,
};
pub use host::{
    HostElicitationHandler, HostInteractiveMetrics, HostInteractiveRegistry, HostSamplingHandler,
    HostSamplingMetrics, MAX_PENDING_HOST_REQUESTS,
};
pub use identity::{adoption_identity, connection_identity};
pub use inbound::{CancelledNotification, FrameReplySink, InboundDispatcher, ReplySink};
pub use interactive::{
    AsyncFnSamplingHandler, ElicitationAction, ElicitationHandler, ElicitationRequest,
    ElicitationResponse, FnElicitationHandler, FnProgressHandler, FnRootsProvider,
    FnSamplingHandler, FnServerRequestHandler, InteractiveMetrics, McpRoot, ProgressHandler,
    ProgressUpdate, RootsProvider, SafeElicitationPolicy, SamplingHandler, SamplingRequest,
    SamplingResponse, ScriptedSamplingHandler, ServerRequestHandler, format_elicitation_summary,
    safe_consent_content, validate_elicitation_content, validate_root_uri,
    validate_sampling_response,
};
pub use interactive_session::{
    CallContextGuard, CallContextSlot, ContextProgressHandler, ElicitationMetrics,
    SessionElicitationHandler, SessionInteractiveContext, SessionSamplingHandler,
};
pub use lazy::{LazyMcpServer, LazyTools, lazy_tools_from_cache};
pub use manage::{
    MCP_CONFIG_ERROR, MCP_REQUEST_ERROR, MCP_SERVER_CONFLICT, MCP_SERVER_NOT_FOUND, ManageError,
    ProbeFailure, ProbeOptions, ProbeReport, add_server, configured_servers, entry_enabled,
    parse_entry_config, probe_configured_server, probe_configured_server_detailed,
    probe_configured_server_with_options, probe_server_async, probe_server_detailed,
    probe_server_detailed_with_options, probe_server_with_options, remove_server, replace_servers,
    set_api_key, set_enabled, status_for_profile, summarize_server,
};
pub use oauth::{
    AuthorizationPrompt, AuthorizationPromptFn, CIMD_CLIENT_METADATA_URL, CIMD_PORTS,
    CallbackResult, DEVICE_GRANT, DevicePollSeam, DevicePrompt, DevicePromptFn, HermesTokenStorage,
    LoginFlow, LoginOutcome, OAuthToken, PasteCallbackFn, SystemDevicePollSeam, TokenStorage,
    access_token, apply_oauth_provider_defaults, cimd_eligible, discover_metadata,
    humanize_oauth_error, is_valid_cimd_url, login_authorization_code,
    login_authorization_code_with_paste, login_device, login_device_with_seam,
    metadata_issuer_allowed, parse_pasted_redirect, pkce_s256, redact_url, safe_filename,
};
pub use oauth_flow_store::{
    FileOAuthFlowStore, MAX_FLOW_RECORDS, MemoryOAuthFlowStore, OAUTH_FLOW_DIR, OAuthFlowRecord,
    OAuthFlowStore,
};
pub use oauth_lease::{
    FileOAuthFlowLeaseStore, FlowLeaseError, FlowLeaseGuard, MemoryOAuthFlowLeaseStore,
    OAUTH_LEASE_DIR, OAuthFlowLease, OAuthFlowLeaseStore,
};
pub use oauth_session::{
    CallbackDeliveryError, DiscoveringFlowApproval, FLOW_TTL_SECS, FlowApprovalHandler,
    FlowApprovalOutcome, FlowStart, FlowStatus, MAX_PENDING_FLOWS, OAuthFlowRegistry,
    RollbackDiscoveringFlowApproval, validate_client_redirect_uri, validate_dashboard_redirect_uri,
};
pub use ownership::{
    ConnectionOwnership, FileOwnershipStore, MemoryOwnershipStore, OwnershipChange, OwnershipError,
    OwnershipLedger, OwnershipStore,
};
pub use port_lease::{
    FilePinnedPortLeaseStore, MemoryPinnedPortLeaseStore, PORT_LEASE_DIR, PinnedPortGuard,
    PinnedPortLease, PinnedPortLeaseStore, PortLeaseError, acquire_first_free_port,
    new_port_lease_owner,
};
pub use protocol::{
    FrameTransport, InMemoryServer, InMemoryTransport, JSONRPC_UNSUPPORTED_PROTOCOL_VERSION,
    ProtocolMode, STATELESS_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
    is_acceptable_discover_version, is_modern_handshake_rejection, is_supported_protocol_version,
    result_protocol_version,
};
pub use registry::{AdoptionGuard, McpServerConnection, McpTool, McpToolSet, builtin_tool_names};
pub use response_cache::{
    DEFAULT_RESPONSE_CACHE_MAX_ENTRIES, DEFAULT_RESPONSE_CACHE_MAX_VALUE_CHARS,
    DEFAULT_RESPONSE_CACHE_TTL_SECS, FileResponseCache, McpResponseCache, MemoryResponseCache,
    RESPONSE_CACHE_FILENAME, RESPONSE_CACHE_LOCK_FILENAME, ResponseCacheClock, ResponseCacheConfig,
    parse_response_cache_setting, response_cache_config_for_profile,
    response_cache_config_for_server, response_cache_config_from_yaml,
};
pub use sampling::{
    AuxiliarySamplingBackend, ModelSamplingHandler, SamplingBackend, SamplingBackendReply,
    SamplingBackendRequest, SamplingCallContext, SamplingConfig, SamplingLogLevel, SamplingMetrics,
    SamplingToolCall, convert_sampling_messages,
};
pub use schema::{
    AdaptedTool, adapt_server_tools, adapt_tool, adapt_utility_tool, normalize_input_schema,
    utility_tool_specs,
};
pub use security::{validate_mcp_server_entry, validate_suspicious_mcp_server_entry};
pub use session::{
    McpSelection, SessionServerStatus, SessionTools, cached_session_statuses,
    invalidate_server_connection, server_name, session_tools, session_tools_with_context,
    session_tools_with_context_and_servers, shutdown_sessions,
};
pub use snapshot_delivery::{
    DEFAULT_DELIVERY_BASE_BACKOFF, DEFAULT_DELIVERY_MAX_ATTEMPTS, DEFAULT_DELIVERY_MAX_BACKOFF,
    MAX_DELIVERY_ATTEMPTS, MAX_DELIVERY_HISTORY, ReqwestSnapshotTransport, SnapshotDeliveryConfig,
    SnapshotDeliveryOutcome, SnapshotDeliveryRecord, SnapshotDeliveryRequest,
    SnapshotDeliveryResponse, SnapshotDeliverySink, SnapshotHttpTransport, SnapshotRetrySleeper,
    SnapshotStreamMode, SystemSnapshotRetrySleeper, WebhookSnapshotSink, encode_snapshot_frame,
    snapshot_delivery_payload, subscribe_snapshot_delivery, subscribe_snapshot_frames,
    subscribe_snapshot_frames_filtered,
};
pub use snapshot_hub::{
    SnapshotCallback, SnapshotChange, SnapshotEvent, SnapshotHub, SnapshotSubscription,
    global_snapshot_hub,
};
pub use supervisor::{
    MaintenanceAction, McpSupervisor, SupervisedServer, SupervisedServerSnapshot, SupervisorPolicy,
    SupervisorState, SupervisorTimers, SystemSupervisorTimers, supervised_from_client,
};
pub use transport::{
    HttpTransport, MAX_HTTP_BODY_BYTES, RemoteTransport, is_streamable_http_rejection,
    proxy_for_url, validate_remote_url,
};
pub use url_elicitation::{
    BrowserOpener, FnBrowserOpener, MAX_ELICITATION_URL_CHARS, MAX_PENDING_URL_ELICITATIONS,
    SystemBrowserOpener, UrlCompletionOutcome, UrlElicitationOpenRequest, UrlElicitationTracker,
    completion_notification_id, elicitation_url_host, validate_elicitation_url,
};
