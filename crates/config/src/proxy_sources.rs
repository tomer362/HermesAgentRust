//! iron-proxy egress credential-firewall registry and configuration
//! (`agent/proxy_sources/iron_proxy.py`).
//!
//! Pure config/bootstrap half of the upstream `proxy_sources` package: the provider registry
//! (bearer, header-auth with aliases, and uncovered SigV4/OAuth providers), token mappings
//! (`mappings.json`), the v0.39 `proxy.yaml` config builder, CA/management-token/audit-log
//! bootstrap, the allowlisted subprocess environment, and the management `POST /v1/reload`
//! client. Every external side effect (secrets, subprocesses, HTTP, randomness) goes through
//! an injectable seam so tests stay deterministic and never touch the network or host config.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

pub const DEFAULT_TUNNEL_PORT: u16 = 9090;
pub const MGMT_PORT_OFFSET: u16 = 2;
pub const MGMT_API_KEY_ENV: &str = "HERMES_IRON_PROXY_MGMT_KEY";
pub const NONCE_ENV: &str = "HERMES_IRON_PROXY_NONCE";
pub const MGMT_RELOAD_TIMEOUT: Duration = Duration::from_secs(15);
pub const STARTUP_GRACE_SECONDS: f64 = 5.0;

pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &[
    "openrouter.ai",
    "*.openrouter.ai",
    "api.openai.com",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
    "api.x.ai",
    "api.mistral.ai",
    "api.groq.com",
    "api.together.xyz",
    "api.deepseek.com",
    "inference.nousresearch.com",
];

/// Provider env-var name -> upstream hosts on which the Authorization Bearer token is swapped.
pub const BEARER_PROVIDERS: &[(&str, &[&str])] = &[
    ("OPENROUTER_API_KEY", &["openrouter.ai", "*.openrouter.ai"]),
    ("OPENAI_API_KEY", &["api.openai.com"]),
    ("GROQ_API_KEY", &["api.groq.com"]),
    ("TOGETHER_API_KEY", &["api.together.xyz"]),
    ("DEEPSEEK_API_KEY", &["api.deepseek.com"]),
    ("MISTRAL_API_KEY", &["api.mistral.ai"]),
    ("XAI_API_KEY", &["api.x.ai"]),
    ("NOUS_API_KEY", &["inference.nousresearch.com"]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderAuthProvider {
    pub env_name: &'static str,
    pub hosts: &'static [&'static str],
    pub match_headers: &'static [&'static str],
    pub aliases: &'static [&'static str],
}

/// Non-Authorization-header providers (v0.39 `match_headers` is case-insensitive).
pub const HEADER_AUTH_PROVIDERS: &[HeaderAuthProvider] = &[
    HeaderAuthProvider {
        env_name: "ANTHROPIC_API_KEY",
        hosts: &["api.anthropic.com"],
        match_headers: &["x-api-key", "Authorization"],
        aliases: &[],
    },
    HeaderAuthProvider {
        env_name: "AZURE_OPENAI_API_KEY",
        hosts: &[
            "*.openai.azure.com",
            "*.cognitiveservices.azure.com",
            "*.services.ai.azure.com",
        ],
        match_headers: &["api-key", "Authorization"],
        aliases: &[],
    },
    HeaderAuthProvider {
        env_name: "GEMINI_API_KEY",
        hosts: &["generativelanguage.googleapis.com"],
        match_headers: &["x-goog-api-key"],
        aliases: &["GOOGLE_API_KEY"],
    },
];

/// Creds that static header replacement cannot swap (SigV4, SDK-minted OAuth): warning only.
pub const NON_BEARER_PROVIDERS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

/// Default SSRF deny list; pass `Some(&[])` to opt out (hermetic tests only).
pub const DEFAULT_UPSTREAM_DENY_CIDRS: &[&str] = &[
    "127.0.0.0/8",
    "::1/128",
    "169.254.0.0/16",
    "fe80::/10",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "fc00::/7",
    "::ffff:0:0/96",
    "100.64.0.0/10",
    "198.18.0.0/15",
];

pub const PROXY_SUBPROCESS_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TZ",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "NO_COLOR",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "SYSTEMROOT",
    "USERPROFILE",
];

pub const PROXY_SUBPROCESS_ENV_STRIP: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenMapping {
    pub proxy_token: String,
    pub real_env_name: String,
    pub upstream_hosts: Vec<String>,
    pub match_headers: Vec<String>,
    pub alias_env_names: Vec<String>,
}

/// Read-only secret seam (host environment, layered profile env, or a test double).
pub trait SecretSource {
    fn names(&self) -> BTreeSet<String>;
    fn value(&self, name: &str) -> Option<String>;
}

#[derive(Clone, Debug, Default)]
pub struct ProcessSecrets {
    values: BTreeMap<String, String>,
}

impl ProcessSecrets {
    pub fn from_process() -> Self {
        Self {
            values: std::env::vars()
                .filter(|(_, value)| !value.is_empty())
                .collect(),
        }
    }

    pub fn from_map(values: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            values: values
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .collect(),
        }
    }
}

impl SecretSource for ProcessSecrets {
    fn names(&self) -> BTreeSet<String> {
        self.values.keys().cloned().collect()
    }

    fn value(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

/// Mint an opaque proxy token (`<prefix>-<32 hex>`).
pub fn mint_proxy_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    let rng = ring::rand::SystemRandom::new();
    let _ = ring::rand::SecureRandom::fill(&rng, &mut bytes);
    mint_proxy_token_from(prefix, &bytes)
}

pub fn mint_proxy_token_from(prefix: &str, entropy: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(entropy);
    let hex: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{prefix}-{hex}")
}

fn default_prefix(env_name: &str) -> String {
    env_name
        .to_ascii_lowercase()
        .replace("_api_key", "")
        .trim_matches('_')
        .to_owned()
}

/// Discover one mapping per known provider present in `secrets` (bearer providers first).
pub fn discover_provider_mappings_with(
    secrets: &dyn SecretSource,
    mut mint: impl FnMut(&str) -> String,
) -> Vec<TokenMapping> {
    let names = secrets.names();
    let mut out = Vec::new();
    for (env_name, hosts) in BEARER_PROVIDERS {
        if names.contains(*env_name) {
            out.push(TokenMapping {
                proxy_token: mint(&default_prefix(env_name)),
                real_env_name: (*env_name).to_owned(),
                upstream_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                match_headers: vec!["Authorization".to_owned()],
                alias_env_names: Vec::new(),
            });
        }
    }
    for provider in HEADER_AUTH_PROVIDERS {
        let present = names.contains(provider.env_name)
            || provider.aliases.iter().any(|alias| names.contains(*alias));
        if present {
            out.push(TokenMapping {
                proxy_token: mint(&default_prefix(provider.env_name)),
                real_env_name: provider.env_name.to_owned(),
                upstream_hosts: provider
                    .hosts
                    .iter()
                    .map(|host| (*host).to_owned())
                    .collect(),
                match_headers: provider
                    .match_headers
                    .iter()
                    .map(|header| (*header).to_owned())
                    .collect(),
                alias_env_names: provider
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
            });
        }
    }
    out
}

pub fn discover_provider_mappings() -> Vec<TokenMapping> {
    discover_provider_mappings_with(&ProcessSecrets::from_process(), mint_proxy_token)
}

pub fn discover_uncovered_providers_with(secrets: &dyn SecretSource) -> Vec<String> {
    let names = secrets.names();
    NON_BEARER_PROVIDERS
        .iter()
        .filter(|name| names.contains(**name))
        .map(|name| (*name).to_owned())
        .collect()
}

pub fn discover_uncovered_providers() -> Vec<String> {
    discover_uncovered_providers_with(&ProcessSecrets::from_process())
}

/// Existing tokens are preserved (containers baked with them keep working), hosts/headers/aliases
/// refresh from `discovered`; `rotate=true` re-mints; undiscovered providers drop.
pub fn merge_mappings(
    existing: &[TokenMapping],
    discovered: &[TokenMapping],
    rotate: bool,
) -> Vec<TokenMapping> {
    let by_name: BTreeMap<&str, &TokenMapping> = if rotate {
        BTreeMap::new()
    } else {
        existing
            .iter()
            .map(|mapping| (mapping.real_env_name.as_str(), mapping))
            .collect()
    };
    discovered
        .iter()
        .map(|mapping| {
            if let Some(previous) = by_name.get(mapping.real_env_name.as_str()) {
                TokenMapping {
                    proxy_token: previous.proxy_token.clone(),
                    ..mapping.clone()
                }
            } else {
                mapping.clone()
            }
        })
        .collect()
}

pub fn state_dir(root: &Path) -> PathBuf {
    root.join("proxy")
}

/// Write a file with 0600 permissions from creation on Unix (atomic rename).
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    file.sync_all().ok();
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)
        .map_err(|error| format!("cannot move {} into place: {error}", path.display()))?;
    Ok(())
}

pub fn write_public(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

/// Read `mappings.json`; empty on missing/corrupt files. Pre-header files get bearer defaults.
pub fn load_mappings(state: &Path) -> Vec<TokenMapping> {
    let Ok(text) = fs::read_to_string(state.join("mappings.json")) else {
        return Vec::new();
    };
    let Ok(payload) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let tokens = payload
        .get("tokens")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in tokens {
        let Some(proxy_token) = item.get("proxy_token").and_then(Value::as_str) else {
            continue;
        };
        let Some(env_name) = item.get("env_name").and_then(Value::as_str) else {
            continue;
        };
        let strings = |key: &str| -> Vec<String> {
            item.get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut match_headers = strings("match_headers");
        if match_headers.is_empty() {
            match_headers.push("Authorization".to_owned());
        }
        out.push(TokenMapping {
            proxy_token: proxy_token.to_owned(),
            real_env_name: env_name.to_owned(),
            upstream_hosts: strings("upstream_hosts"),
            match_headers,
            alias_env_names: strings("alias_env_names"),
        });
    }
    out
}

pub fn mappings_json(mappings: &[TokenMapping]) -> Value {
    json!({
        "version": 1,
        "tokens": mappings.iter().map(|mapping| json!({
            "proxy_token": mapping.proxy_token,
            "env_name": mapping.real_env_name,
            "upstream_hosts": mapping.upstream_hosts,
            "match_headers": mapping.match_headers,
            "alias_env_names": mapping.alias_env_names,
        })).collect::<Vec<_>>(),
    })
}

pub fn write_mappings(state: &Path, mappings: &[TokenMapping]) -> Result<PathBuf, String> {
    let path = state.join("mappings.json");
    let rendered = serde_json::to_string_pretty(&mappings_json(mappings))
        .map_err(|error| format!("cannot serialize mappings: {error}"))?;
    write_private(&path, rendered.as_bytes())?;
    Ok(path)
}

#[derive(Clone, Debug)]
pub struct ProxyConfigOptions<'a> {
    pub mappings: &'a [TokenMapping],
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub tunnel_port: u16,
    pub audit_log: Option<PathBuf>,
    pub allowed_hosts: Option<Vec<String>>,
    /// `None` = default SSRF deny list; `Some(vec![])` opts out.
    pub upstream_deny_cidrs: Option<Vec<String>>,
    pub http_listen: Option<Vec<String>>,
    /// Injected platform/bridge outcome; production passes the detected bind addresses.
    pub default_listens: Option<Vec<String>>,
}

impl<'a> ProxyConfigOptions<'a> {
    pub fn new(mappings: &'a [TokenMapping], ca_cert: PathBuf, ca_key: PathBuf) -> Self {
        Self {
            mappings,
            ca_cert,
            ca_key,
            tunnel_port: DEFAULT_TUNNEL_PORT,
            audit_log: None,
            allowed_hosts: None,
            upstream_deny_cidrs: None,
            http_listen: None,
            default_listens: None,
        }
    }
}

/// iron-proxy YAML config (v0.39.0 schema). Real secrets come from iron-proxy's own env
/// (`source: {type: env}`); the sandbox never sees them.
pub fn build_proxy_config(options: ProxyConfigOptions<'_>) -> Value {
    let mut hosts: Vec<String> = options.allowed_hosts.clone().unwrap_or_else(|| {
        DEFAULT_ALLOWED_HOSTS
            .iter()
            .map(|host| (*host).to_owned())
            .collect()
    });
    for mapping in options.mappings {
        for host in &mapping.upstream_hosts {
            if !hosts.contains(host) {
                hosts.push(host.clone());
            }
        }
    }
    let deny_cidrs: Vec<String> = options.upstream_deny_cidrs.clone().unwrap_or_else(|| {
        DEFAULT_UPSTREAM_DENY_CIDRS
            .iter()
            .map(|cidr| (*cidr).to_owned())
            .collect()
    });
    let secrets_rules: Vec<Value> = options
        .mappings
        .iter()
        .map(|mapping| {
            let match_headers: Vec<String> = if mapping.match_headers.is_empty() {
                vec!["Authorization".to_owned()]
            } else {
                mapping.match_headers.clone()
            };
            json!({
                "source": {"type": "env", "var": mapping.real_env_name},
                "replace": {
                    "proxy_value": mapping.proxy_token,
                    "match_headers": match_headers,
                    "match_query": true,
                    "match_body": false,
                    "require": true,
                },
                "rules": mapping.upstream_hosts.iter().map(|host| json!({"host": host})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let listen_list = options
        .http_listen
        .or(options.default_listens)
        .unwrap_or_else(|| vec![format!("127.0.0.1:{}", options.tunnel_port)]);
    let primary_listen = listen_list
        .first()
        .cloned()
        .unwrap_or_else(|| format!("127.0.0.1:{}", options.tunnel_port));
    let bind_host = primary_listen
        .rsplit_once(':')
        .map(|(host, _)| if host.is_empty() { "127.0.0.1" } else { host })
        .unwrap_or("127.0.0.1");
    let tunnel_port = options.tunnel_port;
    json!({
        "dns": {"listen": "127.0.0.1:0", "proxy_ip": "127.0.0.1"},
        "proxy": {
            "tunnel_listen": primary_listen,
            "http_listen": format!("{bind_host}:{}", tunnel_port.saturating_add(1)),
            "https_listen": "127.0.0.1:0",
            "max_request_body_bytes": 16 * 1024 * 1024,
            "max_response_body_bytes": 0,
            "upstream_response_header_timeout": "120s",
            "upstream_deny_cidrs": deny_cidrs,
        },
        "metrics": {"listen": "127.0.0.1:0"},
        "management": {
            "listen": format!("127.0.0.1:{}", tunnel_port.saturating_add(MGMT_PORT_OFFSET)),
            "api_key_env": MGMT_API_KEY_ENV,
        },
        "tls": {
            "ca_cert": options.ca_cert.display().to_string(),
            "ca_key": options.ca_key.display().to_string(),
            "cert_cache_size": 1000,
            "leaf_cert_expiry_hours": 168,
        },
        "transforms": [
            {"name": "allowlist", "config": {"domains": hosts}},
            {"name": "secrets", "config": {"secrets": secrets_rules}},
        ],
        "log": {"level": "info"},
    })
}

/// Render the config as safe YAML (no Python tags). The file holds proxy tokens.
pub fn render_proxy_config(config: &Value) -> String {
    crate::document::render_value(config, false)
}

pub fn write_proxy_config(state: &Path, config: &Value) -> Result<PathBuf, String> {
    let path = state.join("proxy.yaml");
    let mut text = render_proxy_config(config);
    text.push('\n');
    write_private(&path, text.as_bytes())?;
    Ok(path)
}

/// Write the bootstrap artifacts: `proxy.yaml`, `mappings.json`, optional management token.
/// CA creation is a separate explicit step because it needs `openssl`.
pub fn bootstrap_config(
    state: &Path,
    mappings: &[TokenMapping],
    options: ProxyConfigOptions<'_>,
    mgmt_mint: impl FnMut(&str) -> String,
) -> Result<(PathBuf, PathBuf, Option<String>), String> {
    fs::create_dir_all(state)
        .map_err(|error| format!("cannot create {}: {error}", state.display()))?;
    let config = build_proxy_config(options);
    let config_path = write_proxy_config(state, &config)?;
    let mappings_path = write_mappings(state, mappings)?;
    let management = config
        .get("management")
        .is_some_and(Value::is_object)
        .then(|| ensure_management_token_with(state, false, mgmt_mint).ok())
        .flatten();
    Ok((config_path, mappings_path, management))
}

/// Management-API bearer key, minted on first call and stored 0600 at
/// `<proxy>/management.token`.
pub fn ensure_management_token(state: &Path) -> Result<String, String> {
    ensure_management_token_with(state, false, mint_proxy_token_from_prefix)
}

fn mint_proxy_token_from_prefix(prefix: &str) -> String {
    mint_proxy_token(prefix)
}

pub fn ensure_management_token_with(
    state: &Path,
    force: bool,
    mut mint: impl FnMut(&str) -> String,
) -> Result<String, String> {
    fs::create_dir_all(state)
        .map_err(|error| format!("cannot create {}: {error}", state.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(state, fs::Permissions::from_mode(0o700));
    }
    let path = state.join("management.token");
    if !force && let Ok(existing) = fs::read_to_string(&path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return Ok(existing.to_owned());
        }
    }
    let token = mint("hermes-mgmt");
    write_private(&path, token.as_bytes())?;
    Ok(token)
}

/// Pre-create the audit log 0600; actionable error on any filesystem failure.
pub fn ensure_audit_log(audit_path: &Path) -> Result<(), String> {
    if let Some(parent) = audit_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(audit_path).map_err(|error| {
        format!(
            "Refusing to start: could not pre-create audit log {} with restrictive permissions ({error}). Move or chmod any existing file at that path and retry.",
            audit_path.display()
        )
    })?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(audit_path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Result of one injectable subprocess invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.error.is_none() && !self.timed_out && self.code == Some(0)
    }
}

pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> CommandOutput;

    /// Run with an explicit child environment (cleared host env) when supported. The default
    /// delegates to [`Self::run`] so existing test runners keep compiling.
    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
        env: Option<&BTreeMap<String, String>>,
    ) -> CommandOutput {
        let _ = env;
        self.run(program, args, timeout)
    }
}

#[derive(Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> CommandOutput {
        self.run_with_env(program, args, timeout, None)
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
        env: Option<&BTreeMap<String, String>>,
    ) -> CommandOutput {
        use std::process::{Command, Stdio};
        use std::time::Instant;
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = env {
            command.env_clear().envs(env);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return CommandOutput {
                    error: Some(error.to_string()),
                    ..CommandOutput::default()
                };
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let out_reader = read(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        let err_reader = read(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        CommandOutput {
            code: status.and_then(|status| status.code()),
            stdout: out_reader.join().unwrap_or_default(),
            stderr: err_reader.join().unwrap_or_default(),
            timed_out: status.is_none(),
            error: None,
        }
    }
}

/// Generate (or return existing) 10-year CA cert + key via an injectable `openssl`.
pub fn ensure_ca_cert_with(
    state: &Path,
    force: bool,
    openssl: &Path,
    runner: &dyn CommandRunner,
) -> Result<(PathBuf, PathBuf), String> {
    fs::create_dir_all(state)
        .map_err(|error| format!("cannot create {}: {error}", state.display()))?;
    let ca_crt = state.join("ca.crt");
    let ca_key = state.join("ca.key");
    if ca_crt.exists() && ca_key.exists() && !force {
        return Ok((ca_crt, ca_key));
    }
    let tmp = tempfile::tempdir().map_err(|error| format!("cannot create temp dir: {error}"))?;
    let tmp_key = tmp.path().join("ca.key");
    let tmp_crt = tmp.path().join("ca.crt");
    let program = openssl.display().to_string();
    let genrsa = runner.run(
        &program,
        &[
            "genrsa".to_owned(),
            "-out".to_owned(),
            tmp_key.display().to_string(),
            "4096".to_owned(),
        ],
        Duration::from_secs(60),
    );
    if !genrsa.success() {
        return Err(format!(
            "openssl genrsa failed: {}",
            genrsa.stderr.chars().take(300).collect::<String>()
        ));
    }
    let req = runner.run(
        &program,
        &[
            "req".to_owned(),
            "-x509".to_owned(),
            "-new".to_owned(),
            "-nodes".to_owned(),
            "-key".to_owned(),
            tmp_key.display().to_string(),
            "-sha256".to_owned(),
            "-days".to_owned(),
            "3650".to_owned(),
            "-subj".to_owned(),
            "/CN=hermes iron-proxy CA".to_owned(),
            "-addext".to_owned(),
            "basicConstraints=critical,CA:TRUE".to_owned(),
            "-addext".to_owned(),
            "keyUsage=critical,keyCertSign".to_owned(),
            "-out".to_owned(),
            tmp_crt.display().to_string(),
        ],
        Duration::from_secs(60),
    );
    if !req.success() {
        return Err(format!(
            "openssl req failed: {}",
            req.stderr.chars().take(300).collect::<String>()
        ));
    }
    let key_bytes =
        fs::read(&tmp_key).map_err(|error| format!("cannot read generated CA key: {error}"))?;
    let crt_bytes =
        fs::read(&tmp_crt).map_err(|error| format!("cannot read generated CA cert: {error}"))?;
    write_private(&ca_key, &key_bytes)?;
    write_public(&ca_crt, &crt_bytes)?;
    Ok((ca_crt, ca_key))
}

/// Infrastructure-only env (PATH, HOME, locale) — never the operator's secrets.
pub fn allowlisted_env_from(env: &dyn Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    PROXY_SUBPROCESS_ENV_ALLOWLIST
        .iter()
        .filter_map(|name| env(name).map(|value| ((*name).to_owned(), value)))
        .collect()
}

/// Injectable secret refresher for the daemon environment (Bitwarden or a test fake).
pub type RefreshSecrets<'a> =
    &'a mut dyn FnMut(&BTreeSet<String>) -> Result<BTreeMap<String, String>, String>;

/// Mapped secrets for the daemon environment, with an optional fail-closed refresh.
pub fn build_proxy_subprocess_env_with(
    mappings: &[TokenMapping],
    secrets: &dyn SecretSource,
    extra_env: Option<&BTreeMap<String, String>>,
    mut refresh: Option<(RefreshSecrets<'_>, bool)>,
) -> Result<BTreeMap<String, String>, String> {
    let process = |name: &str| secrets.value(name);
    let mut env = allowlisted_env_from(&process);
    let needed: BTreeSet<String> = mappings
        .iter()
        .map(|mapping| mapping.real_env_name.clone())
        .collect();
    for mapping in mappings {
        let value = process(&mapping.real_env_name).or_else(|| {
            mapping
                .alias_env_names
                .iter()
                .find_map(|alias| process(alias))
        });
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            env.insert(mapping.real_env_name.clone(), value);
        }
    }
    if let Some((refresher, allow_env_fallback)) = refresh.as_mut() {
        let refreshed = refresher(&needed)?;
        // Only mapped names cross into the daemon env; unrelated vault secrets must not leak.
        for (name, value) in &refreshed {
            if needed.contains(name) {
                env.insert(name.clone(), value.clone());
            }
        }
        let missing: Vec<&String> = needed
            .iter()
            .filter(|name| !refreshed.contains_key(*name))
            .collect();
        if !missing.is_empty() && !*allow_env_fallback {
            return Err(format!(
                "Bitwarden refresh did not return secrets for {missing:?}. Add the secrets to your BWS project, switch to credential_source: env, or set proxy.allow_env_fallback: true."
            ));
        }
    }
    if let Some(extra) = extra_env {
        env.extend(extra.clone());
    }
    for name in PROXY_SUBPROCESS_ENV_STRIP {
        env.remove(*name);
    }
    env.entry("NO_COLOR".to_owned())
        .or_insert_with(|| "1".to_owned());
    Ok(env)
}

pub fn build_proxy_subprocess_env(
    mappings: &[TokenMapping],
    secrets: &dyn SecretSource,
    extra_env: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    build_proxy_subprocess_env_with(mappings, secrets, extra_env, None).unwrap_or_default()
}

/// Read `"host:port"` (empty host = loopback).
pub fn parse_listen(value: &Value) -> Option<(String, u16)> {
    let text = value.as_str()?;
    let (host, port) = text.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    Some((
        if host.is_empty() {
            "127.0.0.1".to_owned()
        } else {
            host.to_owned()
        },
        port,
    ))
}

pub fn config_listen(config: &Value, section: &str, keys: &[&str]) -> Option<(String, u16)> {
    let block = config.get(section)?.as_object()?;
    keys.iter()
        .find_map(|key| block.get(*key).and_then(parse_listen))
}

pub fn management_listen(config: &Value) -> Option<(String, u16)> {
    config_listen(config, "management", &["listen"])
}

pub fn probe_target(config: &Value, default_port: u16) -> (String, u16) {
    config_listen(config, "proxy", &["tunnel_listen", "http_listen"])
        .unwrap_or_else(|| ("127.0.0.1".to_owned(), default_port))
}

/// Injectable HTTP seam for reload/management probes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

pub trait ProxyHttpClient: Send + Sync {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, String>;
}

/// Bounded plain-HTTP client for the loopback management API (POST /v1/reload).
#[derive(Default)]
pub struct LoopbackHttpClient;

impl ProxyHttpClient for LoopbackHttpClient {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        let without_scheme = request
            .url
            .strip_prefix("http://")
            .ok_or_else(|| "unsupported management URL".to_owned())?;
        let (authority, path) = match without_scheme.find('/') {
            Some(index) => (&without_scheme[..index], &without_scheme[index..]),
            None => (without_scheme, "/"),
        };
        let address: SocketAddr = authority
            .to_socket_addrs()
            .map_err(|_| "cannot resolve management host".to_owned())?
            .next()
            .ok_or_else(|| "cannot resolve management host".to_owned())?;
        let mut stream = TcpStream::connect_timeout(&address, request.timeout)
            .map_err(|error| format!("could not reach the management API ({error})"))?;
        let _ = stream.set_read_timeout(Some(request.timeout));
        let _ = stream.set_write_timeout(Some(request.timeout));
        let mut head = format!(
            "{} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {}\r\n",
            request.method,
            request.body.len()
        );
        for (name, value) in &request.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&request.body))
            .map_err(|error| format!("could not write management request ({error})"))?;
        let mut buf = Vec::new();
        stream
            .take(64 * 1024)
            .read_to_end(&mut buf)
            .map_err(|error| format!("could not read management response ({error})"))?;
        decode_loopback_response(&buf)
    }
}

fn decode_chunked_body(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|window| window == b"\r\n")?;
        let line = std::str::from_utf8(&data[..line_end]).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size.saturating_add(2) || &data[size..size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Some(out)
}

/// Decode one bounded HTTP/1.1 response, including `Transfer-Encoding: chunked` bodies.
pub fn decode_loopback_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let Some(head_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Err("malformed management response".to_owned());
    };
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let body_bytes = &raw[head_end + 4..];
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "malformed management response".to_owned())?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
        })
    });
    let decoded = if chunked {
        decode_chunked_body(body_bytes)
            .ok_or_else(|| "malformed chunked management response".to_owned())?
    } else {
        body_bytes.to_vec()
    };
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(&decoded).into_owned(),
    })
}

fn reload_error(status: u16, body: &str) -> String {
    let body: String = body.chars().take(500).collect();
    match status {
        422 => format!(
            "iron-proxy rejected the new config (validation failed; the running ruleset is unchanged): {body}"
        ),
        401 => "management API rejected our key (401).  The running daemon was started with a different management.token — run `hermes egress restart`.".to_owned(),
        other => format!("management reload failed (HTTP {other}): {body}"),
    }
}

/// `POST /v1/reload` (validation failures leave the running config untouched).
pub fn reload_proxy_with(
    state: &Path,
    pid_alive: impl Fn(u32) -> bool,
    http: &dyn ProxyHttpClient,
) -> Result<(), String> {
    let pid = fs::read_to_string(state.join("iron-proxy.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            "iron-proxy is not running — nothing to reload.  Run `hermes egress start`.".to_owned()
        })?;
    if !pid_alive(pid) {
        return Err(
            "iron-proxy is not running — nothing to reload.  Run `hermes egress start`.".to_owned(),
        );
    }
    let config_path = state.join("proxy.yaml");
    let config = fs::read_to_string(&config_path)
        .ok()
        .and_then(|text| crate::document::parse_document(&text).ok())
        .unwrap_or(Value::Null);
    let (host, port) = management_listen(&config).ok_or_else(|| {
        "The generated proxy.yaml has no management listener (written before reload support).  Re-run `hermes egress setup` and use `hermes egress restart` this one time.".to_owned()
    })?;
    let token = fs::read_to_string(state.join("management.token"))
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "management.token is missing — re-run `hermes egress setup`, then `hermes egress restart`.".to_owned())?;
    let request = HttpRequest {
        method: "POST".to_owned(),
        url: format!("http://{host}:{port}/v1/reload"),
        headers: vec![("Authorization".to_owned(), format!("Bearer {token}"))],
        body: Vec::new(),
        timeout: MGMT_RELOAD_TIMEOUT,
    };
    let response = http.send(&request).map_err(|error| {
        format!(
            "could not reach the management API at {host}:{port} ({error}). If the daemon was started before reload support, run `hermes egress restart` once."
        )
    })?;
    match response.status {
        200 => Ok(()),
        status => Err(reload_error(status, &response.body)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn mapping(
        name: &str,
        token: &str,
        hosts: &[&str],
        headers: &[&str],
        aliases: &[&str],
    ) -> TokenMapping {
        TokenMapping {
            proxy_token: token.to_owned(),
            real_env_name: name.to_owned(),
            upstream_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
            match_headers: headers.iter().map(|header| (*header).to_owned()).collect(),
            alias_env_names: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
        }
    }

    #[test]
    fn registry_discovers_bearer_and_header_auth_with_aliases() {
        let secrets = ProcessSecrets::from_map([
            ("OPENAI_API_KEY".to_owned(), "sk".to_owned()),
            ("GOOGLE_API_KEY".to_owned(), "g".to_owned()),
            ("AWS_ACCESS_KEY_ID".to_owned(), "aws".to_owned()),
        ]);
        let discovered =
            discover_provider_mappings_with(&secrets, |prefix| format!("{prefix}-token"));
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].real_env_name, "OPENAI_API_KEY");
        assert_eq!(discovered[0].proxy_token, "openai-token");
        assert_eq!(discovered[0].match_headers, ["Authorization"]);
        assert_eq!(discovered[1].real_env_name, "GEMINI_API_KEY");
        assert_eq!(discovered[1].match_headers, ["x-goog-api-key"]);
        assert_eq!(discovered[1].alias_env_names, ["GOOGLE_API_KEY"]);
        assert_eq!(
            discover_uncovered_providers_with(&secrets),
            ["AWS_ACCESS_KEY_ID"]
        );
    }

    #[test]
    fn merge_preserves_existing_tokens_and_rotates_on_request() {
        let existing = vec![mapping(
            "OPENAI_API_KEY",
            "old-token",
            &["api.openai.com"],
            &["Authorization"],
            &[],
        )];
        let discovered = vec![
            mapping(
                "OPENAI_API_KEY",
                "new-token",
                &["api.openai.com", "*.openai.com"],
                &["Authorization"],
                &[],
            ),
            mapping(
                "GEMINI_API_KEY",
                "gem-token",
                &["generativelanguage.googleapis.com"],
                &["x-goog-api-key"],
                &["GOOGLE_API_KEY"],
            ),
        ];
        let merged = merge_mappings(&existing, &discovered, false);
        assert_eq!(merged[0].proxy_token, "old-token");
        assert_eq!(merged[0].upstream_hosts.len(), 2);
        assert_eq!(merged[1].proxy_token, "gem-token");
        let rotated = merge_mappings(&existing, &discovered, true);
        assert_eq!(rotated[0].proxy_token, "new-token");
    }

    #[test]
    fn mappings_round_trip_and_pre_header_files_default_to_bearer() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_dir(dir.path());
        write_mappings(
            &state,
            &[mapping(
                "ANTHROPIC_API_KEY",
                "tok",
                &["api.anthropic.com"],
                &["x-api-key", "Authorization"],
                &[],
            )],
        )
        .unwrap();
        let loaded = load_mappings(&state);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].match_headers, ["x-api-key", "Authorization"]);
        fs::write(
            state.join("mappings.json"),
            r#"{"version":1,"tokens":[{"proxy_token":"t","env_name":"OPENAI_API_KEY","upstream_hosts":["api.openai.com"]}]}"#,
        )
        .unwrap();
        let legacy = load_mappings(&state);
        assert_eq!(legacy[0].match_headers, ["Authorization"]);
        assert!(legacy[0].alias_env_names.is_empty());
    }

    #[test]
    fn config_builder_emits_v039_schema_with_fail_closed_rules() {
        let mappings = vec![mapping(
            "ANTHROPIC_API_KEY",
            "hermes-proxy-abc",
            &["api.anthropic.com"],
            &["x-api-key", "Authorization"],
            &[],
        )];
        let mut options = ProxyConfigOptions::new(&mappings, "/ca.crt".into(), "/ca.key".into());
        options.tunnel_port = 9090;
        options.allowed_hosts = Some(vec!["api.anthropic.com".into()]);
        let config = build_proxy_config(options);
        assert_eq!(config["proxy"]["tunnel_listen"], "127.0.0.1:9090");
        assert_eq!(config["proxy"]["http_listen"], "127.0.0.1:9091");
        assert_eq!(config["management"]["listen"], "127.0.0.1:9092");
        assert_eq!(config["management"]["api_key_env"], MGMT_API_KEY_ENV);
        let deny = config["proxy"]["upstream_deny_cidrs"].as_array().unwrap();
        assert!(deny.iter().any(|cidr| cidr == "169.254.0.0/16"));
        let transforms = config["transforms"].as_array().unwrap();
        assert_eq!(
            transforms[0]["config"]["domains"],
            json!(["api.anthropic.com"])
        );
        let rule = &transforms[1]["config"]["secrets"][0];
        assert_eq!(rule["source"]["type"], "env");
        assert_eq!(rule["replace"]["require"], true);
        assert_eq!(rule["replace"]["match_query"], true);
        assert_eq!(rule["replace"]["match_body"], false);
        assert_eq!(
            rule["replace"]["match_headers"],
            json!(["x-api-key", "Authorization"])
        );
        assert_eq!(rule["rules"][0]["host"], "api.anthropic.com");
        let rendered = render_proxy_config(&config);
        assert!(
            rendered.contains("api_key_env: HERMES_IRON_PROXY_MGMT_KEY"),
            "{rendered}"
        );
        let parsed = crate::document::parse_document(&rendered).unwrap();
        assert_eq!(parsed["proxy"]["tunnel_listen"], "127.0.0.1:9090");
        // Deny opt-out is explicit.
        let mut opts = ProxyConfigOptions::new(&mappings, "/ca.crt".into(), "/ca.key".into());
        opts.allowed_hosts = Some(vec![]);
        opts.upstream_deny_cidrs = Some(vec![]);
        let opened = build_proxy_config(opts);
        assert_eq!(opened["proxy"]["upstream_deny_cidrs"], json!([]));
    }

    struct FakeCommandRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        write_files: bool,
    }

    impl CommandRunner for FakeCommandRunner {
        fn run(&self, program: &str, args: &[String], _timeout: Duration) -> CommandOutput {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            if self.write_files && args.first().map(String::as_str) == Some("genrsa") {
                let out = args
                    .iter()
                    .position(|arg| arg == "-out")
                    .and_then(|index| args.get(index + 1))
                    .unwrap()
                    .clone();
                fs::write(out, "PRIVATE KEY").unwrap();
            }
            if self.write_files && args.first().map(String::as_str) == Some("req") {
                let out = args
                    .iter()
                    .position(|arg| arg == "-out")
                    .and_then(|index| args.get(index + 1))
                    .unwrap()
                    .clone();
                fs::write(out, "CERTIFICATE").unwrap();
            }
            CommandOutput {
                code: Some(0),
                ..CommandOutput::default()
            }
        }
    }

    #[test]
    fn bootstrap_writes_private_files_and_ca_with_injected_runner() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_dir(dir.path());
        let mappings = vec![mapping(
            "OPENAI_API_KEY",
            "hermes-proxy-secret",
            &["api.openai.com"],
            &["Authorization"],
            &[],
        )];
        let runner = FakeCommandRunner {
            calls: Mutex::new(Vec::new()),
            write_files: true,
        };
        let (ca_crt, ca_key) =
            ensure_ca_cert_with(&state, false, Path::new("openssl"), &runner).unwrap();
        assert_eq!(fs::read_to_string(&ca_crt).unwrap(), "CERTIFICATE");
        assert_eq!(fs::read_to_string(&ca_key).unwrap(), "PRIVATE KEY");
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].1[0], "genrsa");
        assert_eq!(calls[1].1[0], "req");
        drop(calls);
        let options = ProxyConfigOptions::new(&mappings, ca_crt, ca_key);
        let (config_path, mappings_path, management) =
            bootstrap_config(&state, &mappings, options, |prefix| {
                format!("{prefix}-mgmt1")
            })
            .unwrap();
        assert!(config_path.exists());
        assert!(mappings_path.exists());
        assert_eq!(management.as_deref(), Some("hermes-mgmt-mgmt1"));
        assert_eq!(
            fs::read_to_string(state.join("management.token")).unwrap(),
            "hermes-mgmt-mgmt1"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&mappings_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        ensure_audit_log(&state.join("audit.log")).unwrap();
        assert!(state.join("audit.log").exists());
        // Second ensure without force keeps the minted token.
        assert_eq!(
            ensure_management_token_with(&state, false, |_| "other".into()).unwrap(),
            "hermes-mgmt-mgmt1"
        );
        assert_eq!(
            ensure_management_token_with(&state, true, |_| "other".into()).unwrap(),
            "other"
        );
    }

    #[test]
    fn subprocess_env_is_allowlisted_and_fails_closed_on_refresh_shortfall() {
        let secrets = ProcessSecrets::from_map([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), "/home/op".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-real".to_owned()),
            ("UNRELATED_SECRET".to_owned(), "leak".to_owned()),
            ("GOOGLE_API_KEY".to_owned(), "gem-real".to_owned()),
            ("HTTPS_PROXY".to_owned(), "http://corp".to_owned()),
        ]);
        let mappings = vec![
            mapping(
                "OPENAI_API_KEY",
                "tok-a",
                &["api.openai.com"],
                &["Authorization"],
                &[],
            ),
            mapping(
                "GEMINI_API_KEY",
                "tok-b",
                &["generativelanguage.googleapis.com"],
                &["x-goog-api-key"],
                &["GOOGLE_API_KEY"],
            ),
        ];
        let mut extra = BTreeMap::new();
        extra.insert("HTTPS_PROXY".to_owned(), "http://recursive".to_owned());
        let env = build_proxy_subprocess_env_with(&mappings, &secrets, Some(&extra), None).unwrap();
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-real")
        );
        assert_eq!(
            env.get("GEMINI_API_KEY").map(String::as_str),
            Some("gem-real")
        );
        assert!(!env.contains_key("UNRELATED_SECRET"));
        assert!(!env.contains_key("HTTPS_PROXY"));
        assert_eq!(env.get("NO_COLOR").map(String::as_str), Some("1"));

        let mut short = |needed: &BTreeSet<String>| -> Result<BTreeMap<String, String>, String> {
            assert!(needed.contains("OPENAI_API_KEY"));
            Ok(BTreeMap::from([(
                "OPENAI_API_KEY".to_owned(),
                "fresh".to_owned(),
            )]))
        };
        let err =
            build_proxy_subprocess_env_with(&mappings, &secrets, None, Some((&mut short, false)))
                .unwrap_err();
        assert!(err.contains("GEMINI_API_KEY"), "{err}");
        let mut ok = |needed: &BTreeSet<String>| -> Result<BTreeMap<String, String>, String> {
            let mut out: BTreeMap<String, String> = needed
                .iter()
                .map(|name| (name.clone(), format!("fresh-{name}")))
                .collect();
            out.insert("UNRELATED_VAULT_SECRET".to_owned(), "leak".to_owned());
            Ok(out)
        };
        let refreshed =
            build_proxy_subprocess_env_with(&mappings, &secrets, None, Some((&mut ok, false)))
                .unwrap();
        assert_eq!(
            refreshed.get("OPENAI_API_KEY").map(String::as_str),
            Some("fresh-OPENAI_API_KEY")
        );
        assert!(!refreshed.contains_key("UNRELATED_VAULT_SECRET"));
    }

    struct FakeHttp {
        response: Result<HttpResponse, String>,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl ProxyHttpClient for FakeHttp {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.response.clone()
        }
    }

    fn reload_state(dir: &Path) -> PathBuf {
        let state = state_dir(dir);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("iron-proxy.pid"), "4321").unwrap();
        fs::write(state.join("iron-proxy.nonce"), "nonce").unwrap();
        fs::write(state.join("management.token"), "mgmt-secret\n").unwrap();
        fs::write(
            state.join("proxy.yaml"),
            "management:\n  listen: 127.0.0.1:9092\n  api_key_env: HERMES_IRON_PROXY_MGMT_KEY\n",
        )
        .unwrap();
        state
    }

    #[test]
    fn reload_posts_bearer_and_maps_errors_without_leaking_token() {
        let dir = tempfile::tempdir().unwrap();
        let state = reload_state(dir.path());
        let fake = FakeHttp {
            response: Ok(HttpResponse {
                status: 200,
                body: String::new(),
            }),
            requests: Mutex::new(Vec::new()),
        };
        reload_proxy_with(&state, |pid| pid == 4321, &fake).unwrap();
        {
            let requests = fake.requests.lock().unwrap();
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].url, "http://127.0.0.1:9092/v1/reload");
            assert_eq!(requests[0].headers[0].0, "Authorization");
            assert_eq!(requests[0].headers[0].1, "Bearer mgmt-secret");
        }
        let rejected = FakeHttp {
            response: Ok(HttpResponse {
                status: 422,
                body: "bad rule".into(),
            }),
            requests: Mutex::new(Vec::new()),
        };
        let error = reload_proxy_with(&state, |_| true, &rejected).unwrap_err();
        assert!(
            error.contains("validation failed") && error.contains("bad rule"),
            "{error}"
        );
        assert!(!error.contains("mgmt-secret"));
        let unauthorized = FakeHttp {
            response: Ok(HttpResponse {
                status: 401,
                body: "nope".into(),
            }),
            requests: Mutex::new(Vec::new()),
        };
        let error = reload_proxy_with(&state, |_| true, &unauthorized).unwrap_err();
        assert!(
            error.contains("401") && error.contains("hermes egress restart"),
            "{error}"
        );
        let unreachable = FakeHttp {
            response: Err("connection refused".into()),
            requests: Mutex::new(Vec::new()),
        };
        let error = reload_proxy_with(&state, |_| true, &unreachable).unwrap_err();
        assert!(
            error.contains("could not reach the management API"),
            "{error}"
        );
        assert!(reload_proxy_with(&state, |_| false, &fake).is_err());
    }

    #[test]
    fn loopback_http_client_talks_to_a_bound_tcp_listener() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).unwrap();
            stream
                .write_all(b"HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 4\r\n\r\nnope")
                .unwrap();
        });
        let response = LoopbackHttpClient
            .send(&HttpRequest {
                method: "POST".to_owned(),
                url: format!("http://127.0.0.1:{}/v1/reload", addr.port()),
                headers: vec![("Authorization".to_owned(), "Bearer t".to_owned())],
                body: Vec::new(),
                timeout: Duration::from_secs(2),
            })
            .unwrap();
        server.join().unwrap();
        assert_eq!(response.status, 422);
        assert_eq!(response.body, "nope");
    }

    #[test]
    fn loopback_http_client_decodes_chunked_responses() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6;ext=1\r\n{\"ok\":\r\n2\r\n1}\r\n0\r\nX-Trailer: 1\r\n\r\n",
                )
                .unwrap();
        });
        let response = LoopbackHttpClient
            .send(&HttpRequest {
                method: "POST".to_owned(),
                url: format!("http://127.0.0.1:{}/v1/reload", addr.port()),
                headers: Vec::new(),
                body: Vec::new(),
                timeout: Duration::from_secs(2),
            })
            .unwrap();
        server.join().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "{\"ok\":1}");
        assert!(
            decode_loopback_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZ\r\n"
            )
            .is_err()
        );
    }
}
