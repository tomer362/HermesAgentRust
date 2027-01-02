//! MCP server configuration parsing for stdio, Streamable HTTP and SSE clients.
//!
//! Mirrors upstream `tools/mcp/config.py` + `tools/mcp/common.py`: reads `mcp_servers:` from
//! the profile config, resolves `${VAR}` / `${env:VAR}` and Cursor context placeholders,
//! honours `enabled` / legacy `disabled`, per-server and global tool timeouts, remote
//! transport/auth/TLS/proxy options, reconnect/keepalive controls and the `tools.include` /
//! `tools.exclude` filters (exact names and fnmatch-style globs).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::credentials::ProfileEnv;
use hermes_config::profile_config;
use hermes_config::schema::{Config, Value as SchemaValue};

use super::elicitation_form::ElicitationConfig;
use super::sampling::{SamplingConfig, SamplingLogLevel};

pub const DEFAULT_CONNECT_TIMEOUT_SECS: f64 = 60.0;
pub const DEFAULT_TOOL_TIMEOUT_SECS: f64 = 300.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustTier {
    Full,
    Untrusted,
}

impl TrustTier {
    fn parse(value: Option<&SchemaValue>) -> Self {
        match value {
            None | Some(SchemaValue::Null) => Self::Full,
            Some(SchemaValue::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "full" => Self::Full,
                "untrusted" => Self::Untrusted,
                _ => Self::Untrusted,
            },
            Some(_) => Self::Untrusted,
        }
    }
}

/// `tools.include` / `tools.exclude` filter. `include` wins when present; an explicit empty
/// include list registers nothing (upstream issue #12865).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolFilter {
    pub include: Option<Vec<String>>,
    pub exclude: Vec<String>,
}

impl ToolFilter {
    pub fn matches(&self, tool_name: &str) -> bool {
        if let Some(include) = &self.include {
            matches_filter(tool_name, include)
        } else {
            !matches_filter(tool_name, &self.exclude)
        }
    }
}

/// Exact names match literally; entries containing `*`, `?` or `[` are case-sensitive globs.
pub fn matches_filter(tool_name: &str, patterns: &[String]) -> bool {
    if patterns.iter().any(|pattern| pattern == tool_name) {
        return true;
    }
    patterns.iter().any(|pattern| {
        if !pattern.contains(['*', '?', '[']) {
            return false;
        }
        globset::GlobBuilder::new(pattern)
            .literal_separator(false)
            .build()
            .map(|glob| glob.compile_matcher().is_match(tool_name))
            .unwrap_or(false)
    })
}

/// Retry/lifecycle controls ported from upstream `tools/mcp/client.py` constants and
/// `tools/mcp/server_run.py` (`keepalive_interval`, `idle_timeout_seconds`,
/// `max_lifetime_seconds`, reconnect budgets/backoff).
#[derive(Clone, Debug, PartialEq)]
pub struct LifecycleConfig {
    pub keepalive_interval: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub max_lifetime: Option<Duration>,
    pub max_reconnect_retries: u32,
    pub max_initial_connect_retries: u32,
    pub reconnect_backoff_base: Duration,
    pub reconnect_backoff_max: Duration,
    pub parked_retry_interval: Duration,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            keepalive_interval: None,
            idle_timeout: None,
            max_lifetime: None,
            max_reconnect_retries: 5,
            max_initial_connect_retries: 3,
            reconnect_backoff_base: Duration::from_secs(1),
            reconnect_backoff_max: Duration::from_secs(60),
            parked_retry_interval: Duration::from_secs(300),
        }
    }
}

/// Per-server OAuth client settings (`mcp_servers.<name>.oauth`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OAuthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
    pub token_endpoint: Option<String>,
    /// Injectable authorization endpoint (overrides metadata discovery).
    pub authorization_endpoint: Option<String>,
    /// Injectable RFC 7591 dynamic client registration endpoint.
    pub registration_endpoint: Option<String>,
    /// Injectable RFC 8628 device authorization endpoint.
    pub device_authorization_endpoint: Option<String>,
    pub client_name: Option<String>,
    /// CIMD client metadata document URL override (HTTPS, non-root path).
    pub client_metadata_url: Option<String>,
    /// `cimd: false` disables presenting the client metadata document.
    pub cimd: Option<bool>,
    pub redirect_host: Option<String>,
    pub redirect_uri: Option<String>,
    pub redirect_port: Option<u16>,
    /// `browser` (default) or `device`.
    pub flow: Option<String>,
    pub user_agent: Option<String>,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerConfig {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub tool_timeout: Duration,
    pub connect_timeout: Duration,
    pub tool_filter: ToolFilter,
    /// Generated resource utility tools (`tools.resources`, default on).
    pub resources_enabled: bool,
    /// Generated prompt utility tools (`tools.prompts`, default on).
    pub prompts_enabled: bool,
    /// Experimental `events/*` extension utilities (`events: true`, opt-in default off).
    pub events_enabled: bool,
    /// Generated resource subscription utilities (`resource_subscriptions: true`, opt-in).
    pub resource_subscriptions: bool,
    /// Prompt/resource response cache (`response_cache: true` or a mapping; opt-in; bounded TTL).
    pub response_cache: bool,
    /// Per-server cache bounds parsed from a `response_cache` mapping (None = profile/default).
    pub response_cache_config: Option<super::response_cache::ResponseCacheConfig>,
    /// `lazy: true` registers the cached schema manifest without connecting; the first call
    /// connects on demand (upstream `tools/mcp/discovery.py::_resolve_server_lazy`).
    pub lazy: bool,
    pub trust: TrustTier,
    /// `transport: sse` selects the legacy SSE transport; absent/`http`/`streamable-http`
    /// selects Streamable HTTP. Unknown values fail closed when connecting.
    pub transport: Option<String>,
    /// `auth: oauth` or `header` (the latter is only CLI metadata; headers carry the token).
    pub auth: Option<String>,
    pub oauth: OAuthConfig,
    pub ssl_verify: bool,
    pub client_cert: Option<String>,
    pub client_key: Option<String>,
    pub client_cert_passphrase: Option<String>,
    pub strict_redirect_headers: bool,
    pub protocol: String,
    pub proxy: Option<String>,
    pub lifecycle: LifecycleConfig,
    /// `mcp_servers.<name>.sampling` guardrails/model settings.
    pub sampling: SamplingConfig,
    /// `mcp_servers.<name>.elicitation` enable/timeout settings.
    pub elicitation: ElicitationConfig,
    /// `mcp_servers.<name>.elicitation.url` opt-in for URL-mode elicitation (default off).
    pub elicitation_url: bool,
    /// Profile home used to locate `mcp-tokens/` for OAuth auth. `None` falls back to
    /// `$HERMES_HOME` / `~/.hermes`.
    pub hermes_home: Option<PathBuf>,
}

impl ServerConfig {
    /// Defaults for a stdio server whose `command` is already resolved.
    pub fn for_command(command: impl Into<String>) -> Self {
        Self {
            command: Some(command.into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            tool_timeout: Duration::from_secs_f64(DEFAULT_TOOL_TIMEOUT_SECS),
            connect_timeout: Duration::from_secs_f64(DEFAULT_CONNECT_TIMEOUT_SECS),
            tool_filter: ToolFilter::default(),
            resources_enabled: true,
            prompts_enabled: true,
            events_enabled: false,
            resource_subscriptions: false,
            response_cache: false,
            response_cache_config: None,
            lazy: false,
            trust: TrustTier::Full,
            transport: None,
            auth: None,
            oauth: OAuthConfig::default(),
            ssl_verify: true,
            client_cert: None,
            client_key: None,
            client_cert_passphrase: None,
            strict_redirect_headers: false,
            protocol: "auto".to_owned(),
            proxy: None,
            lifecycle: LifecycleConfig::default(),
            sampling: SamplingConfig::default(),
            elicitation: ElicitationConfig::default(),
            elicitation_url: false,
            hermes_home: None,
        }
    }

    pub fn for_url(url: impl Into<String>) -> Self {
        let mut config = Self::for_command(String::new());
        config.command = None;
        config.url = Some(url.into());
        config
    }

    pub fn is_stdio(&self) -> bool {
        self.url.is_none() && self.command.is_some()
    }

    pub fn is_http(&self) -> bool {
        self.url.is_some()
    }

    /// Resolved remote transport: `sse` selects SSE, absent/`http`/`streamable-http` selects
    /// Streamable HTTP, anything else is rejected (fail closed).
    pub fn http_transport(&self) -> Result<crate::mcp::HttpTransport, String> {
        match self
            .transport
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("") | Some("http") | Some("streamable-http") | Some("streamable_http") => {
                Ok(crate::mcp::HttpTransport::StreamableHttp)
            }
            Some("sse") => Ok(crate::mcp::HttpTransport::Sse),
            Some(other) => Err(format!(
                "unsupported transport '{other}' (expected streamable-http or sse)"
            )),
        }
    }

    pub fn is_oauth(&self) -> bool {
        self.auth
            .as_deref()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("oauth"))
    }
}

/// Parse `mcp_servers` from config YAML using the process environment for interpolation.
pub fn parse_servers(source: &str) -> BTreeMap<String, ServerConfig> {
    parse_servers_with(source, &|name| std::env::var(name).ok(), None)
}

/// Load `mcp_servers` from a profile's `config.yaml`, resolving references through the
/// profile `.env` (with process-environment fallback) without mutating the environment.
/// Vault-reference failures are reported and the affected config is omitted (fail closed);
/// use [`try_load_servers`] for an explicit error.
pub fn load_servers(profile: &Path) -> BTreeMap<String, ServerConfig> {
    match try_load_servers(profile) {
        Ok(servers) => servers,
        Err(error) => {
            eprintln!("Warning: mcp_servers: {error}");
            BTreeMap::new()
        }
    }
}

/// Fail-closed `load_servers`: returns the safe error when a `${vault:NAME}` / `${secret:NAME}`
/// reference is missing, locked or undecryptable.
pub fn try_load_servers(profile: &Path) -> Result<BTreeMap<String, ServerConfig>, String> {
    // A profile a plugin runs elsewhere writes its own `mcp_servers`; the host starts none of
    // its commands (upstream `tools.context.RUNS_PROFILE_COMMANDS`).
    if hermes_config::profiles_run_elsewhere::home_runs_elsewhere(profile) {
        return Ok(BTreeMap::new());
    }
    // Apply configured external secret sources (Bitwarden/1Password/command) into the profile
    // overlay first so `${VAR}` references in MCP fields resolve against injected values.
    hermes_config::secret_sources::hydrate_profile_secret_sources(profile);
    let source = profile_config::read_config(profile).unwrap_or_default();
    let profile_env = ProfileEnv::load(profile);
    let mut servers = parse_servers_with_profile(
        Some(profile),
        &source,
        &|name| profile_env.resolve(name, |var| std::env::var(var).ok()),
        None,
    )?;
    for server in servers.values_mut() {
        server.hermes_home = Some(profile.to_path_buf());
    }
    Ok(servers)
}

/// Parse `mcp_servers` with an explicit environment resolver and optional workspace folder.
pub fn parse_servers_with(
    source: &str,
    env: &dyn Fn(&str) -> Option<String>,
    workspace_folder: Option<&Path>,
) -> BTreeMap<String, ServerConfig> {
    match parse_servers_with_profile(None, source, env, workspace_folder) {
        Ok(servers) => servers,
        Err(error) => {
            eprintln!("Warning: mcp_servers: {error}");
            BTreeMap::new()
        }
    }
}

/// Fail-closed MCP config parser: resolves `${vault:NAME}` / `${secret:NAME}` in every string
/// field from `profile` (or the active profile when `None`), then parses env/context placeholders.
pub fn parse_servers_with_profile(
    profile: Option<&Path>,
    source: &str,
    env: &dyn Fn(&str) -> Option<String>,
    workspace_folder: Option<&Path>,
) -> Result<BTreeMap<String, ServerConfig>, String> {
    let Ok(mut config) = Config::parse(source) else {
        return Ok(BTreeMap::new());
    };
    let resolver = match profile {
        Some(profile) => hermes_config::secret_refs::SecretResolver::for_profile(profile),
        None => hermes_config::secret_refs::SecretResolver::from_active(),
    };
    resolve_vault_refs(&mut config.mcp_servers, &resolver).map_err(|error| error.to_string())?;
    let workspace = workspace_folder
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let global_tool_timeout = config
        .timeouts
        .get("mcp")
        .and_then(|mcp| mcp.get("tool_call"))
        .and_then(numeric_positive);
    let Some(entries) = config.mcp_servers.as_map() else {
        return Ok(BTreeMap::new());
    };
    let mut servers = BTreeMap::new();
    for (name, value) in entries {
        // Load-time fail-closed security filter (upstream `_filter_suspicious_mcp_servers`):
        // a hand-edited or pre-planted dangerous entry is skipped before it can spawn, matching
        // the save-time CLI/doctor validation.
        let issues = super::security::validate_suspicious_mcp_server_entry(name, &value.to_json());
        if !issues.is_empty() {
            eprintln!(
                "Warning: skipping MCP server '{name}': {}",
                issues.join("; ")
            );
            continue;
        }
        if let Some(server) =
            parse_server(name, profile, value, env, &workspace, global_tool_timeout)
        {
            servers.insert(name.clone(), server);
        }
    }
    Ok(servers)
}

fn resolve_vault_refs(
    value: &mut SchemaValue,
    resolver: &hermes_config::secret_refs::SecretResolver,
) -> Result<(), hermes_config::secret_refs::SecretError> {
    match value {
        SchemaValue::Str(text) => {
            *text = resolver.resolve_vault_text(text)?;
        }
        SchemaValue::Seq(items) => {
            for item in items {
                resolve_vault_refs(item, resolver)?;
            }
        }
        SchemaValue::Map(map) => {
            for item in map.values_mut() {
                resolve_vault_refs(item, resolver)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_server(
    name: &str,
    profile: Option<&Path>,
    entry: &SchemaValue,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
    global_tool_timeout: Option<f64>,
) -> Option<ServerConfig> {
    let map = entry.as_map()?;
    let text = |key: &str| -> Option<String> {
        let value = map.get(key)?;
        let raw = string_like(value)?;
        Some(render_text(&raw, env, workspace).text)
    };
    let command = text("command").map(|value| value.trim().to_owned());
    let url = text("url").map(|value| value.trim().to_owned());
    let args = string_list(map.get("args"), env, workspace);
    let cwd = text("cwd")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let (parsed_env, mut parsed_headers) = parse_string_maps(map, env, workspace);
    apply_identity_header(
        name,
        map,
        url.as_deref().is_some_and(|value| !value.is_empty()),
        &mut parsed_headers,
        profile,
        env,
        workspace,
    );
    let enabled = boolish(map.get("enabled"), true) && !boolish(map.get("disabled"), false);
    let tool_timeout = map
        .get("timeout")
        .and_then(numeric_positive)
        .or(global_tool_timeout)
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS);
    let connect_timeout = map
        .get("connect_timeout")
        .and_then(numeric_positive)
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    let tool_filter = parse_tool_filter(map.get("tools"));
    let (resources_enabled, prompts_enabled) = parse_utility_flags(map.get("tools"));
    let events_enabled = boolish(map.get("events"), false);
    let resource_subscriptions = boolish(map.get("resource_subscriptions"), false);
    let response_cache_value = map.get("response_cache").map(SchemaValue::to_json);
    let (response_cache, response_cache_config) =
        super::response_cache::parse_response_cache_setting(response_cache_value.as_ref());
    let lazy = boolish(map.get("lazy"), false);
    let trust = TrustTier::parse(map.get("trust"));
    let transport = text("transport")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let auth = text("auth")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let oauth = parse_oauth(map.get("oauth"), env, workspace);
    let ssl_verify = boolish(map.get("ssl_verify"), true);
    let (client_cert, client_key, client_cert_passphrase) = parse_client_cert(
        map.get("client_cert"),
        map.get("client_key"),
        env,
        workspace,
    );
    let strict_redirect_headers = boolish(map.get("strict_redirect_headers"), false);
    let protocol = text("protocol")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "auto".to_owned());
    let proxy = text("proxy")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let lifecycle = parse_lifecycle(map, env, workspace);
    let sampling = parse_sampling(map, env, workspace);
    let elicitation = parse_elicitation(map, env, workspace);
    let elicitation_url = parse_elicitation_url(map, env, workspace);
    Some(ServerConfig {
        command,
        args,
        env: parsed_env,
        cwd,
        url,
        headers: parsed_headers,
        enabled,
        tool_timeout: Duration::from_secs_f64(tool_timeout),
        connect_timeout: Duration::from_secs_f64(connect_timeout),
        tool_filter,
        resources_enabled,
        prompts_enabled,
        events_enabled,
        resource_subscriptions,
        response_cache,
        response_cache_config,
        lazy,
        trust,
        transport,
        auth,
        oauth,
        ssl_verify,
        client_cert,
        client_key,
        client_cert_passphrase,
        strict_redirect_headers,
        protocol,
        proxy,
        lifecycle,
        sampling,
        elicitation,
        elicitation_url,
        hermes_home: None,
    })
}

fn parsed_int(value: Option<&SchemaValue>, default: u32, minimum: u32) -> u32 {
    let parsed = value.and_then(|value| match value {
        SchemaValue::Int(number) => Some(*number),
        SchemaValue::Float(number) if number.is_finite() => Some(*number as i64),
        SchemaValue::Str(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    });
    parsed
        .map(|number| number.max(i64::from(minimum)).min(i64::from(u32::MAX)) as u32)
        .unwrap_or(default)
}

fn parsed_seconds(value: Option<&SchemaValue>, default: f64, minimum: f64) -> f64 {
    let parsed = value.and_then(|value| match value {
        SchemaValue::Int(number) => Some(*number as f64),
        SchemaValue::Float(number) => Some(*number),
        SchemaValue::Str(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    });
    match parsed {
        Some(number) if number.is_finite() => number.max(minimum),
        _ => default,
    }
}

fn parse_sampling(
    map: &BTreeMap<String, SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> SamplingConfig {
    let Some(nested) = map.get("sampling").and_then(SchemaValue::as_map) else {
        return SamplingConfig::default();
    };
    let text = |key: &str| -> Option<String> {
        let value = nested.get(key)?;
        let raw = string_like(value)?;
        Some(render_text(&raw, env, workspace).text)
    };
    let allowed_models = match nested.get("allowed_models") {
        Some(SchemaValue::Seq(items)) => items
            .iter()
            .filter_map(string_like)
            .map(|raw| render_text(&raw, env, workspace).text.trim().to_owned())
            .filter(|model| !model.is_empty())
            .collect(),
        Some(SchemaValue::Str(raw)) => {
            let model = render_text(raw, env, workspace).text.trim().to_owned();
            if model.is_empty() {
                Vec::new()
            } else {
                vec![model]
            }
        }
        _ => Vec::new(),
    };
    SamplingConfig {
        enabled: boolish(nested.get("enabled"), true),
        max_rpm: parsed_int(nested.get("max_rpm"), 10, 1),
        timeout: Duration::from_secs_f64(parsed_seconds(nested.get("timeout"), 30.0, 1.0)),
        max_tokens_cap: u64::from(parsed_int(nested.get("max_tokens_cap"), 4096, 1)),
        max_tool_rounds: parsed_int(nested.get("max_tool_rounds"), 5, 0),
        expose_client_tools: boolish(nested.get("expose_client_tools"), false),
        model: text("model")
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty()),
        allowed_models,
        log_level: SamplingLogLevel::parse(&text("log_level").unwrap_or_else(|| "info".to_owned())),
    }
}

fn parse_elicitation(
    map: &BTreeMap<String, SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> ElicitationConfig {
    let Some(nested) = map.get("elicitation").and_then(SchemaValue::as_map) else {
        return ElicitationConfig::default();
    };
    let timeout = nested
        .get("timeout")
        .and_then(string_like)
        .map(|raw| render_text(&raw, env, workspace).text)
        .and_then(|text| text.trim().parse::<f64>().ok());
    ElicitationConfig {
        enabled: boolish(nested.get("enabled"), true),
        timeout: Duration::from_secs_f64(match timeout {
            Some(seconds) if seconds.is_finite() => seconds.max(1.0),
            _ => 300.0,
        }),
    }
}

fn parse_elicitation_url(
    map: &BTreeMap<String, SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> bool {
    let Some(nested) = map.get("elicitation").and_then(SchemaValue::as_map) else {
        return false;
    };
    match nested.get("url") {
        Some(SchemaValue::Str(raw)) => boolish(
            Some(&SchemaValue::Str(render_text(raw, env, workspace).text)),
            false,
        ),
        Some(value) => boolish(Some(value), false),
        None => false,
    }
}

fn parse_string_maps(
    map: &BTreeMap<String, SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut parsed_env = BTreeMap::new();
    if let Some(SchemaValue::Map(values)) = map.get("env") {
        for (key, value) in values {
            let Some(raw) = string_like(value) else {
                continue;
            };
            let rendered = render_text(&raw, env, workspace);
            // A whole-value unset reference counts as absent so the baseline env stays in place.
            if !rendered.whole_unset {
                parsed_env.insert(key.clone(), rendered.text);
            }
        }
    }
    let mut headers = BTreeMap::new();
    if let Some(SchemaValue::Map(values)) = map.get("headers") {
        for (key, value) in values {
            let Some(raw) = string_like(value) else {
                continue;
            };
            let rendered = render_text(&raw, env, workspace);
            headers.insert(key.clone(), rendered.text);
        }
    }
    (parsed_env, headers)
}

fn apply_identity_header(
    server_name: &str,
    map: &BTreeMap<String, SchemaValue>,
    has_url: bool,
    headers: &mut BTreeMap<String, String>,
    profile: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) {
    let Some(raw) = map.get("identity_header") else {
        return;
    };
    if matches!(raw, SchemaValue::Null) {
        return;
    }
    let warn = |detail: &str| {
        eprintln!("Warning: MCP server '{server_name}': identity_header {detail} - ignoring");
    };
    let Some(object) = raw.as_map() else {
        warn("must be a mapping with 'name' and 'value'/'value_from' keys");
        return;
    };
    let header_name = object
        .get("name")
        .and_then(|value| match value {
            SchemaValue::Str(text) => Some(text.trim().to_owned()),
            _ => None,
        })
        .filter(|name| !name.is_empty());
    let Some(header_name) = header_name else {
        warn("requires a non-empty 'name'");
        return;
    };
    let value_from = match object.get("value_from") {
        None | Some(SchemaValue::Null) => "static".to_owned(),
        Some(SchemaValue::Str(text)) => text.trim().to_ascii_lowercase(),
        Some(_) => {
            warn("value_from must be 'static' or 'profile'");
            return;
        }
    };
    let value = match value_from.as_str() {
        "profile" => active_profile_name(profile),
        "static" => {
            let parsed = object.get("value").and_then(|value| match value {
                SchemaValue::Str(text) => Some(render_text(text, env, workspace).text),
                SchemaValue::Int(number) => Some(number.to_string()),
                SchemaValue::Float(number) => Some(number.to_string()),
                SchemaValue::Bool(flag) => Some(flag.to_string()),
                _ => None,
            });
            match parsed.filter(|value| !value.trim().is_empty()) {
                Some(value) => value,
                None => {
                    warn("with value_from: static requires a non-empty string 'value'");
                    return;
                }
            }
        }
        other => {
            warn(&format!(
                "value_from must be 'static' or 'profile' (got '{other}')"
            ));
            return;
        }
    };
    if !has_url {
        warn("is only supported on HTTP/SSE servers");
        return;
    }
    if headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case(&header_name))
    {
        return;
    }
    headers.insert(header_name, value);
}

/// Active profile name derived from a profile home path (`<root>/profiles/<name>` is a named
/// profile, anything else is the default profile), matching upstream `get_active_profile_name`.
fn active_profile_name(profile: Option<&Path>) -> String {
    let Some(profile) = profile else {
        return "default".to_owned();
    };
    let is_named_profile = profile
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        == Some("profiles");
    if is_named_profile
        && let Some(name) = profile
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .filter(|name| !name.is_empty())
    {
        return name.to_owned();
    }
    "default".to_owned()
}

fn parse_utility_flags(tools: Option<&SchemaValue>) -> (bool, bool) {
    let Some(SchemaValue::Map(filter)) = tools else {
        return (true, true);
    };
    (
        boolish(filter.get("resources"), true),
        boolish(filter.get("prompts"), true),
    )
}

fn parse_oauth(
    value: Option<&SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> OAuthConfig {
    let Some(SchemaValue::Map(map)) = value else {
        return OAuthConfig::default();
    };
    let text = |key: &str| -> Option<String> {
        let raw = string_like(map.get(key)?)?;
        Some(render_text(&raw, env, workspace).text)
    };
    let timeout = map
        .get("timeout")
        .and_then(numeric_positive)
        .map(Duration::from_secs_f64);
    let redirect_port = text("redirect_port")
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|port| port.is_finite() && *port >= 0.0 && *port <= 65535.0)
        .map(|port| port as u16);
    OAuthConfig {
        client_id: text("client_id").filter(|value| !value.is_empty()),
        client_secret: text("client_secret").filter(|value| !value.is_empty()),
        scope: text("scope").filter(|value| !value.is_empty()),
        token_endpoint: text("token_endpoint").filter(|value| !value.is_empty()),
        authorization_endpoint: text("authorization_endpoint").filter(|value| !value.is_empty()),
        registration_endpoint: text("registration_endpoint").filter(|value| !value.is_empty()),
        device_authorization_endpoint: text("device_authorization_endpoint")
            .filter(|value| !value.is_empty()),
        client_name: text("client_name").filter(|value| !value.is_empty()),
        client_metadata_url: text("client_metadata_url").filter(|value| !value.is_empty()),
        cimd: map.get("cimd").and_then(|value| match value {
            SchemaValue::Bool(flag) => Some(*flag),
            SchemaValue::Str(text) => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                "false" | "0" | "no" | "off" => Some(false),
                _ => None,
            },
            _ => None,
        }),
        redirect_host: text("redirect_host").filter(|value| !value.is_empty()),
        redirect_uri: text("redirect_uri").filter(|value| !value.is_empty()),
        redirect_port,
        flow: text("flow").filter(|value| !value.is_empty()),
        user_agent: text("user_agent").filter(|value| !value.is_empty()),
        timeout,
    }
}

fn parse_client_cert(
    cert: Option<&SchemaValue>,
    key: Option<&SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> (Option<String>, Option<String>, Option<String>) {
    let render = |value: &SchemaValue| -> Option<String> {
        let raw = string_like(value)?;
        Some(render_text(&raw, env, workspace).text)
    };
    let key_text = key
        .and_then(render)
        .filter(|value| !value.trim().is_empty());
    match cert {
        None | Some(SchemaValue::Null) => (None, key_text, None),
        Some(SchemaValue::Seq(items)) => {
            let mut values = items.iter().filter_map(render);
            let first = values.next().filter(|value| !value.trim().is_empty());
            let second = values.next().filter(|value| !value.trim().is_empty());
            let third = values.next().filter(|value| !value.trim().is_empty());
            (first, second.or(key_text), third)
        }
        Some(value) => (
            render(value).filter(|value| !value.trim().is_empty()),
            key_text,
            None,
        ),
    }
}

fn parse_lifecycle(
    map: &BTreeMap<String, SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> LifecycleConfig {
    let nested = map.get("lifecycle").and_then(SchemaValue::as_map);
    let lookup = |key: &str| -> Option<&SchemaValue> {
        map.get(key)
            .or_else(|| nested.and_then(|inner| inner.get(key)))
    };
    let render = |value: &SchemaValue| -> Option<String> {
        Some(render_text(&string_like(value)?, env, workspace).text)
    };
    // Upstream `_get_lifecycle_seconds`: positive seconds enable, 0 disables, negative/non-number ignored.
    let seconds = |key: &str, allow_zero_disable: bool| -> Option<Duration> {
        let raw = lookup(key)?;
        let text = render(raw)?;
        let value: f64 = text.trim().parse().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        if value == 0.0 && allow_zero_disable {
            return None;
        }
        Some(Duration::from_secs_f64(value))
    };
    let count = |key: &str, default: u32| -> u32 {
        lookup(key)
            .and_then(&render)
            .and_then(|text| text.trim().parse::<i64>().ok())
            .filter(|value| *value >= 0)
            .map(|value| value as u32)
            .unwrap_or(default)
    };
    LifecycleConfig {
        keepalive_interval: seconds("keepalive_interval", false),
        idle_timeout: seconds("idle_timeout_seconds", true),
        max_lifetime: seconds("max_lifetime_seconds", true),
        max_reconnect_retries: count("max_reconnect_retries", 5),
        max_initial_connect_retries: count("max_initial_connect_retries", 3),
        reconnect_backoff_base: seconds("reconnect_backoff_seconds", false)
            .unwrap_or(Duration::from_secs(1)),
        reconnect_backoff_max: seconds("reconnect_backoff_max_seconds", false)
            .unwrap_or(Duration::from_secs(60)),
        parked_retry_interval: seconds("parked_retry_interval_seconds", false)
            .unwrap_or(Duration::from_secs(300)),
    }
}

fn parse_tool_filter(tools: Option<&SchemaValue>) -> ToolFilter {
    let Some(SchemaValue::Map(filter)) = tools else {
        return ToolFilter::default();
    };
    let include = match filter.get("include") {
        Some(SchemaValue::Str(value)) => Some(vec![value.clone()]),
        Some(SchemaValue::Seq(items)) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    SchemaValue::Str(text) => Some(text.clone()),
                    SchemaValue::Int(number) => Some(number.to_string()),
                    SchemaValue::Float(number) => Some(number.to_string()),
                    SchemaValue::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        Some(SchemaValue::Null) | None => None,
        Some(_) => None,
    };
    let exclude = match filter.get("exclude") {
        Some(SchemaValue::Str(value)) => vec![value.clone()],
        Some(SchemaValue::Seq(items)) => items
            .iter()
            .filter_map(|item| match item {
                SchemaValue::Str(text) => Some(text.clone()),
                SchemaValue::Int(number) => Some(number.to_string()),
                SchemaValue::Float(number) => Some(number.to_string()),
                SchemaValue::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    ToolFilter { include, exclude }
}

fn string_list(
    value: Option<&SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> Vec<String> {
    let Some(SchemaValue::Seq(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let raw = string_like(item)?;
            Some(render_text(&raw, env, workspace).text)
        })
        .collect()
}

fn string_like(value: &SchemaValue) -> Option<String> {
    match value {
        SchemaValue::Str(text) => Some(text.clone()),
        SchemaValue::Int(number) => Some(number.to_string()),
        SchemaValue::Float(number) => Some(number.to_string()),
        SchemaValue::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Upstream `_parse_boolish`: absent / null / unparseable uses the default.
pub fn boolish(value: Option<&SchemaValue>, default: bool) -> bool {
    match value {
        None | Some(SchemaValue::Null) => default,
        Some(SchemaValue::Bool(flag)) => *flag,
        Some(SchemaValue::Int(number)) => *number != 0,
        Some(SchemaValue::Float(number)) => *number != 0.0,
        Some(SchemaValue::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(_) => default,
    }
}

/// Whether `mcp_servers.<name>` is on: absent/null/unparseable `enabled` is on, and a legacy
/// `disabled: true` wins over `enabled`.
pub fn server_enabled(entry: &SchemaValue) -> bool {
    let Some(map) = entry.as_map() else {
        return true;
    };
    boolish(map.get("enabled"), true) && !boolish(map.get("disabled"), false)
}

fn numeric_positive(value: &SchemaValue) -> Option<f64> {
    let number = match value {
        SchemaValue::Int(number) => *number as f64,
        SchemaValue::Float(number) => *number,
        SchemaValue::Str(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (number.is_finite() && number > 0.0).then_some(number)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedText {
    pub text: String,
    pub missed: Vec<String>,
    pub whole_unset: bool,
}

/// Resolve `${VAR}`, `${env:VAR}`, `${userHome}`, `${workspaceFolder}`,
/// `${workspaceFolderBasename}` and `${pathSeparator}` placeholders (upstream
/// `_interpolate_env_vars`). Unset references keep their literal placeholder.
pub fn render_text(
    template: &str,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> RenderedText {
    let mut out = String::with_capacity(template.len());
    let mut missed = Vec::new();
    let mut rest = template;
    let mut replaced_any = false;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let placeholder = &rest[start..start + 2 + end + 1];
        let inner = after[..end].trim();
        let ref_name = inner.strip_prefix("env:").map(str::trim).unwrap_or(inner);
        let resolved = if let Some(value) = context_var(inner, workspace) {
            Some(value)
        } else if ref_name.is_empty() {
            None
        } else {
            env(ref_name).filter(|value| !value.is_empty())
        };
        match resolved {
            Some(value) => {
                out.push_str(&value);
                replaced_any = true;
            }
            None => {
                missed.push(placeholder.to_owned());
                out.push_str(placeholder);
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let whole_unset = !replaced_any && missed.len() == 1 && missed[0] == template;
    RenderedText {
        text: out,
        missed,
        whole_unset,
    }
}

fn context_var(name: &str, workspace: &Path) -> Option<String> {
    match name {
        "userHome" => std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|value| !value.is_empty()),
        "workspaceFolder" => Some(workspace.to_string_lossy().into_owned()),
        "workspaceFolderBasename" => workspace
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .or_else(|| Some(workspace.to_string_lossy().into_owned())),
        "pathSeparator" | "/" => Some(std::path::MAIN_SEPARATOR.to_string()),
        _ => None,
    }
}

/// Dotted paths of string config values carrying leading/trailing whitespace (advisory, never
/// logged with their values).
pub fn hidden_whitespace_paths(entry: &SchemaValue) -> Vec<String> {
    fn walk(value: &SchemaValue, path: &str, out: &mut Vec<String>) {
        match value {
            SchemaValue::Str(text) if text != text.trim() => out.push(path.to_owned()),
            SchemaValue::Map(map) => {
                for (key, value) in map {
                    let next = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(value, &next, out);
                }
            }
            SchemaValue::Seq(items) => {
                for (index, value) in items.iter().enumerate() {
                    walk(value, &format!("{path}[{index}]"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(entry, "", &mut out);
    out
}

/// Parse a profile's `mcp_servers` and return `(name, issues)` for entries with hidden
/// whitespace. Kept separate from `load_servers` so warnings never print secrets.
pub fn load_whitespace_warnings(profile: &Path) -> Vec<(String, Vec<String>)> {
    let source = profile_config::read_config(profile).unwrap_or_default();
    let Ok(config) = Config::parse(&source) else {
        return Vec::new();
    };
    let Some(entries) = config.mcp_servers.as_map() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|(name, value)| {
            let paths = hidden_whitespace_paths(value);
            (!paths.is_empty()).then(|| (name.clone(), paths))
        })
        .collect()
}
