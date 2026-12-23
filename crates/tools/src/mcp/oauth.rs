//! MCP OAuth 2.1: token storage/refresh plus interactive authorization-code + PKCE, RFC 7591
//! dynamic client registration and RFC 8628 device authorization with injectable endpoints.
//!
//! Ports the on-disk contract of upstream `tools/mcp/oauth.py::HermesTokenStorage`:
//! `HERMES_HOME/mcp-tokens/<safe-server-name>.json` (tokens), `.client.json` (client
//! registration), `.meta.json` (authorization-server metadata), written atomically at 0600
//! under a 0700 directory. Absolute `expires_at` stamps survive restarts.
//!
//! Discovery uses RFC 9728 protected-resource metadata followed by RFC 8414/OIDC
//! authorization-server metadata, with `oauth.{authorization_endpoint, token_endpoint,
//! registration_endpoint, device_authorization_endpoint}` as injectable overrides for tests and
//! pre-provisioned providers. Browser login binds a bounded loopback callback listener; device
//! login prints/passes a user code and polls with RFC 8628 error handling. Tokens are only
//! persisted after a successful grant.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::config::OAuthConfig;

pub const TOKEN_DIR: &str = "mcp-tokens";
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const DEFAULT_REDIRECT_HOST: &str = "127.0.0.1";
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const DEFAULT_CALLBACK_TIMEOUT_SECS: f64 = 300.0;
const DEFAULT_REQUEST_TIMEOUT_SECS: f64 = 30.0;

/// Persistent OAuth token shape (compatible with upstream/SDK JSON).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Absolute unix expiry stamp stamped on write (not an SDK model field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
}

impl OAuthToken {
    pub fn is_expired(&self, now_unix: f64, leeway_secs: f64) -> bool {
        if let Some(expiry) = self.expires_at.filter(|value| value.is_finite()) {
            return expiry <= now_unix + leeway_secs;
        }
        if let Some(expires_in) = self.expires_in {
            return now_unix >= expires_in as f64 - leeway_secs;
        }
        false
    }
}

/// Sanitize a server name for use as a filename (`[^\w\-]` -> `_`, trimmed, max 128).
pub fn safe_filename(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('_');
    let truncated: String = trimmed.chars().take(128).collect();
    if truncated.is_empty() {
        "default".to_owned()
    } else {
        truncated
    }
}

fn resolve_home(hermes_home: Option<&Path>) -> PathBuf {
    if let Some(home) = hermes_home {
        return home.to_path_buf();
    }
    if let Ok(home) = std::env::var("HERMES_HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home);
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hermes")
}

#[cfg(unix)]
fn tighten_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    tighten_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("token"),
        std::process::id()
    ));
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temp, path)
}

/// Per-server token directory store: `mcp-tokens/<safe-name>.json` and siblings.
#[derive(Clone, Debug)]
pub struct TokenStorage {
    server_name: String,
    dir: PathBuf,
}

/// Upstream name for the same store.
pub type HermesTokenStorage = TokenStorage;

impl TokenStorage {
    pub fn new(server_name: impl Into<String>, hermes_home: Option<&Path>) -> Self {
        let server_name = server_name.into();
        let dir = resolve_home(hermes_home).join(TOKEN_DIR);
        Self { server_name, dir }
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn tokens_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.json", safe_filename(&self.server_name)))
    }

    pub fn client_info_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.client.json", safe_filename(&self.server_name)))
    }

    pub fn metadata_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.meta.json", safe_filename(&self.server_name)))
    }

    pub fn has_cached_tokens(&self) -> bool {
        self.tokens_path().is_file()
    }

    fn read_json(path: &Path) -> Option<Value> {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str::<Value>(&text).ok()
    }

    /// Read tokens, rebasing relative `expires_in` from `expires_at` or the file mtime.
    pub fn load_tokens(&self) -> Option<OAuthToken> {
        let path = self.tokens_path();
        let value = Self::read_json(&path)?;
        let object = value.as_object()?;
        let access_token = object.get("access_token")?.as_str()?.to_owned();
        if access_token.is_empty() {
            return None;
        }
        let string_field = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
        let mut expires_in = object.get("expires_in").and_then(Value::as_i64);
        // A corrupt absolute stamp ("soon", NaN, an object) reads as expired so the caller
        // refreshes rather than shipping a stale bearer token (upstream #118714).
        let expires_at = object.get("expires_at").map(|value| {
            value
                .as_f64()
                .filter(|number| number.is_finite())
                .unwrap_or(0.0)
        });
        if let Some(expiry) = expires_at {
            let remaining = expiry - now_unix();
            expires_in = Some(if remaining > 0.0 { remaining as i64 } else { 0 });
        } else if let Some(relative) = object.get("expires_in").and_then(Value::as_i64) {
            let mtime = fs::metadata(&path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0);
            let remaining = mtime + relative as f64 - now_unix();
            expires_in = Some(if remaining > 0.0 { remaining as i64 } else { 0 });
        }
        Some(OAuthToken {
            access_token,
            token_type: string_field("token_type"),
            refresh_token: string_field("refresh_token"),
            expires_in,
            scope: string_field("scope"),
            expires_at,
        })
    }

    pub fn save_tokens(&self, token: &OAuthToken) -> io::Result<()> {
        let mut payload = serde_json::to_value(token)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if let Some(object) = payload.as_object_mut()
            && let Some(expires_in) = token.expires_in
        {
            object.insert(
                "expires_at".to_owned(),
                serde_json::json!(now_unix() + expires_in as f64),
            );
        }
        let text = serde_json::to_vec(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.tokens_path(), &text)
    }

    pub fn load_metadata(&self) -> Option<Value> {
        let value = Self::read_json(&self.metadata_path())?;
        value.is_object().then_some(value)
    }

    pub fn save_metadata(&self, metadata: &Value) -> io::Result<()> {
        let text = serde_json::to_vec(metadata)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.metadata_path(), &text)
    }

    /// Cached RFC 7591 client registration (`.client.json`), if readable.
    pub fn load_client_info(&self) -> Option<Value> {
        let value = Self::read_json(&self.client_info_path())?;
        value.as_object().filter(|map| {
            map.get("client_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        })?;
        Some(value)
    }

    /// Persist client registration, coercing a secret-bearing registration without an explicit
    /// auth method to `client_secret_post` (Supabase-style DCR).
    pub fn save_client_info(&self, info: &Value) -> io::Result<()> {
        let mut info = info.clone();
        if let Some(map) = info.as_object_mut() {
            let has_secret = map
                .get("client_secret")
                .and_then(Value::as_str)
                .is_some_and(|secret| !secret.is_empty());
            let method = map
                .get("token_endpoint_auth_method")
                .and_then(Value::as_str)
                .unwrap_or("");
            if has_secret && (method.is_empty() || method == "none") {
                map.insert(
                    "token_endpoint_auth_method".to_owned(),
                    Value::String("client_secret_post".to_owned()),
                );
            }
        }
        let text = serde_json::to_vec(&info)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.client_info_path(), &text)
    }

    pub fn cimd_rejected_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.cimd-off", safe_filename(&self.server_name)))
    }

    pub fn cimd_rejected(&self) -> bool {
        self.cimd_rejected_path().exists()
    }

    pub fn mark_cimd_rejected(&self) {
        if let Some(parent) = self.cimd_rejected_path().parent()
            && tighten_dir(parent).is_ok()
        {
            let _ = fs::write(self.cimd_rejected_path(), b"");
        }
    }

    /// Snapshot existing token/client/metadata bytes (filename -> bytes) for rollback after a
    /// failed re-authorization.
    pub fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        let mut snapshot = BTreeMap::new();
        for path in [
            self.tokens_path(),
            self.client_info_path(),
            self.metadata_path(),
        ] {
            if let (Some(name), Ok(bytes)) =
                (path.file_name().and_then(|n| n.to_str()), fs::read(&path))
            {
                snapshot.insert(name.to_owned(), bytes);
            }
        }
        snapshot
    }

    /// Restore a snapshot (removing any newly written state). `only_if_absent` skips the
    /// rollback when a concurrent successful write already replaced the state files.
    pub fn restore(&self, snapshot: &BTreeMap<String, Vec<u8>>, only_if_absent: bool) {
        if only_if_absent
            && [
                self.tokens_path(),
                self.client_info_path(),
                self.metadata_path(),
            ]
            .iter()
            .any(|path| path.exists())
        {
            return;
        }
        self.remove(false);
        for (name, bytes) in snapshot {
            let _ = write_private(&self.dir.join(name), bytes);
        }
    }

    /// Remove a dead DCR registration (keeping tokens for a later re-register) and a `.bak`
    /// backup; true when a client file was removed.
    pub fn poison_client_registration(&self) -> bool {
        let client_path = self.client_info_path();
        if !client_path.exists() {
            return false;
        }
        let _ = fs::copy(&client_path, client_path.with_extension("json.bak"));
        let _ = fs::remove_file(&client_path);
        let _ = fs::remove_file(self.metadata_path());
        true
    }

    /// Drop tokens/client registration, keeping discovered metadata when requested.
    pub fn remove(&self, keep_metadata: bool) {
        for path in [
            Some(self.tokens_path()),
            Some(self.client_info_path()),
            Some(
                self.dir
                    .join(format!("{}.cimd-off", safe_filename(&self.server_name))),
            ),
            (!keep_metadata).then(|| self.metadata_path()),
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(path);
        }
    }

    pub fn strip_refresh_token(&self) {
        let Some(mut value) = Self::read_json(&self.tokens_path()) else {
            return;
        };
        let Some(object) = value.as_object_mut() else {
            return;
        };
        object.remove("refresh_token");
        if let Ok(text) = serde_json::to_vec(&value) {
            let _ = write_private(&self.tokens_path(), &text);
        }
    }
}

pub fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn base64_encode(bytes: &[u8], url_safe: bool, pad: bool) -> String {
    const URL_ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    const STD_ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let alphabet = if url_safe { URL_ALPHABET } else { STD_ALPHABET };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((triple >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[((triple >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(triple & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Random URL-safe token material (base64url of 32 random bytes from UUID v4 CSPRNG calls).
fn random_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64_encode(&bytes, true, false)
}

/// RFC 7636 S256 code challenge: base64url(SHA-256(verifier)) without padding.
pub fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64_encode(&digest, true, false)
}

fn user_agent(oauth: &OAuthConfig) -> String {
    oauth
        .user_agent
        .clone()
        .unwrap_or_else(|| format!("Hermes-Agent/{}", env!("CARGO_PKG_VERSION")))
}

fn request_timeout(oauth: &OAuthConfig) -> Duration {
    let configured = oauth
        .timeout
        .map(|timeout| timeout.as_secs_f64())
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
    Duration::from_secs_f64(configured.clamp(0.5, DEFAULT_REQUEST_TIMEOUT_SECS))
}

fn callback_timeout(oauth: &OAuthConfig) -> Duration {
    Duration::from_secs_f64(
        oauth
            .timeout
            .map(|timeout| timeout.as_secs_f64())
            .unwrap_or(DEFAULT_CALLBACK_TIMEOUT_SECS)
            .max(0.1),
    )
}

fn build_http_client(oauth: &OAuthConfig) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(request_timeout(oauth))
        .timeout(request_timeout(oauth))
        .build()
        .map_err(|error| format!("could not build OAuth HTTP client: {error}"))
}

fn endpoint_origin(server_url: &str) -> Result<(reqwest::Url, String), String> {
    let parsed = reqwest::Url::parse(server_url)
        .map_err(|error| format!("invalid MCP URL '{}': {error}", redact_url(server_url)))?;
    let origin = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or_default()
    );
    let origin = if let Some(port) = parsed.port() {
        format!("{origin}:{port}")
    } else {
        origin
    };
    Ok((parsed, origin))
}

fn metadata_object(mut value: Value) -> Option<Map<String, Value>> {
    value.as_object_mut().map(std::mem::take)
}

fn apply_endpoint_overrides(
    meta: &mut Map<String, Value>,
    oauth: &OAuthConfig,
) -> Result<(), String> {
    for (key, candidate) in [
        ("token_endpoint", oauth.token_endpoint.as_deref()),
        (
            "authorization_endpoint",
            oauth.authorization_endpoint.as_deref(),
        ),
        (
            "registration_endpoint",
            oauth.registration_endpoint.as_deref(),
        ),
        (
            "device_authorization_endpoint",
            oauth.device_authorization_endpoint.as_deref(),
        ),
    ] {
        if let Some(candidate) = candidate.filter(|value| !value.trim().is_empty()) {
            let validated = validate_endpoint(candidate)?;
            meta.insert(key.to_owned(), Value::String(validated));
        }
    }
    Ok(())
}

/// Fetch OAuth protected-resource + authorization-server metadata. Explicit endpoint config
/// overrides discovered values so tests/pre-provisioned providers can avoid network discovery.
pub async fn discover_metadata(
    client: &reqwest::Client,
    server_url: &str,
    oauth: &OAuthConfig,
    timeout: Duration,
) -> Result<Map<String, Value>, String> {
    let (parsed, origin) = endpoint_origin(server_url)?;
    let ua = user_agent(oauth);
    let mut authorization_servers: Vec<String> = Vec::new();
    let mut resource_metadata: Option<Map<String, Value>> = None;
    let mut prm_urls = vec![format!("{origin}/.well-known/oauth-protected-resource")];
    let path = parsed.path().trim_matches('/');
    if !path.is_empty() {
        prm_urls.push(format!(
            "{origin}/.well-known/oauth-protected-resource/{path}"
        ));
    }
    for candidate in prm_urls {
        if let Ok(response) = client
            .get(&candidate)
            .header("User-Agent", &ua)
            .header("Accept", "application/json")
            .timeout(timeout)
            .send()
            .await
            && response.status().is_success()
            && let Ok(value) = response.json::<Value>().await
            && let Some(map) = value.as_object()
        {
            if let Some(servers) = map.get("authorization_servers").and_then(Value::as_array) {
                authorization_servers
                    .extend(servers.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            resource_metadata = Some(map.clone());
            if !authorization_servers.is_empty() {
                break;
            }
        }
    }
    let mut bases = authorization_servers;
    bases.push(origin.clone());
    let mut discovered: Option<Map<String, Value>> = None;
    for base in bases {
        let trimmed = base.trim_end_matches('/');
        for suffix in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let candidate = format!("{trimmed}{suffix}");
            if let Ok(response) = client
                .get(&candidate)
                .header("User-Agent", &ua)
                .header("Accept", "application/json")
                .timeout(timeout)
                .send()
                .await
                && response.status().is_success()
                && let Ok(value) = response.json::<Value>().await
                && let Some(map) = value.as_object()
                && map
                    .get("token_endpoint")
                    .and_then(Value::as_str)
                    .is_some_and(|endpoint| !endpoint.is_empty())
            {
                discovered = Some(map.clone());
                break;
            }
        }
        if discovered.is_some() {
            break;
        }
    }
    let mut merged = discovered.unwrap_or_default();
    if let Some(resource) = resource_metadata {
        for key in ["resource", "authorization_servers", "scopes_supported"] {
            if !merged.contains_key(key)
                && let Some(value) = resource.get(key)
            {
                merged.insert(key.to_owned(), value.clone());
            }
        }
    }
    apply_endpoint_overrides(&mut merged, oauth)?;
    if !merged
        .get("token_endpoint")
        .and_then(Value::as_str)
        .is_some_and(|endpoint| !endpoint.is_empty())
    {
        return Err(format!(
            "no OAuth token endpoint discovered for {}; set oauth.token_endpoint or provide oauth.authorization_endpoint + oauth.token_endpoint",
            redact_url(server_url)
        ));
    }
    Ok(merged)
}

/// Resolve metadata for a login flow: cached metadata, overlaid explicit endpoints, then discovery
/// when a required endpoint is still missing.
async fn resolve_login_metadata(
    http: &reqwest::Client,
    storage: &TokenStorage,
    server_url: &str,
    oauth: &OAuthConfig,
    flow: LoginFlow,
) -> Result<Map<String, Value>, String> {
    let timeout = request_timeout(oauth);
    let mut meta = storage
        .load_metadata()
        .and_then(metadata_object)
        .unwrap_or_default();
    apply_endpoint_overrides(&mut meta, oauth)?;
    let has = |meta: &Map<String, Value>, key: &str| {
        meta.get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    let complete = match flow {
        LoginFlow::Browser => has(&meta, "authorization_endpoint") && has(&meta, "token_endpoint"),
        LoginFlow::Device => {
            has(&meta, "device_authorization_endpoint") && has(&meta, "token_endpoint")
        }
    };
    if !complete {
        match discover_metadata(http, server_url, oauth, timeout).await {
            Ok(fetched) => {
                meta.extend(fetched);
                apply_endpoint_overrides(&mut meta, oauth)?;
            }
            Err(error) => {
                if !has(&meta, "token_endpoint") {
                    return Err(error);
                }
            }
        }
    }
    if !has(&meta, "token_endpoint") {
        return Err(format!(
            "no OAuth token endpoint discovered for {}; set oauth.token_endpoint or run `hermes mcp login` with a provider metadata document",
            redact_url(server_url)
        ));
    }
    match flow {
        LoginFlow::Browser if !has(&meta, "authorization_endpoint") => {
            return Err(format!(
                "no OAuth authorization endpoint discovered for {}; set oauth.authorization_endpoint",
                redact_url(server_url)
            ));
        }
        LoginFlow::Device if !has(&meta, "device_authorization_endpoint") => {
            return Err(
                "Server does not advertise device authorization; use --flow browser if supported"
                    .to_owned(),
            );
        }
        _ => {}
    }
    let meta_value = Value::Object(meta.clone());
    if let Err(error) = storage.save_metadata(&meta_value) {
        return Err(format!("could not persist OAuth metadata: {error}"));
    }
    Ok(meta)
}

fn validate_endpoint(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|error| {
        format!(
            "invalid OAuth token endpoint '{}': {error}",
            redact_url(url)
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "invalid OAuth token endpoint '{}': scheme must be http or https with a host",
            redact_url(url)
        ));
    }
    Ok(parsed.to_string())
}

/// Redact URL userinfo and credential-shaped query values before showing an error.
pub fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("***");
        let _ = parsed.set_password(Some("***"));
    }
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| {
            let lower = key.to_ascii_lowercase();
            let sensitive = [
                "token",
                "access_token",
                "api_key",
                "apikey",
                "key",
                "secret",
                "password",
                "auth",
                "signature",
                "sig",
            ]
            .iter()
            .any(|needle| lower.contains(needle));
            (
                key.into_owned(),
                if sensitive {
                    "***".to_owned()
                } else {
                    value.into_owned()
                },
            )
        })
        .collect();
    if !pairs.is_empty() {
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    parsed.to_string()
}

fn client_endpoint_auth(
    oauth: &OAuthConfig,
    client_info: Option<&Value>,
) -> (Option<String>, Option<String>, String) {
    let from_info = |key: &str| {
        client_info
            .and_then(|info| info.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let client_id = oauth.client_id.clone().or_else(|| from_info("client_id"));
    let client_secret = oauth
        .client_secret
        .clone()
        .or_else(|| from_info("client_secret"));
    let method = from_info("token_endpoint_auth_method").unwrap_or_else(|| {
        if client_secret.is_some() {
            "client_secret_post".to_owned()
        } else {
            "none".to_owned()
        }
    });
    (client_id, client_secret, method)
}

#[allow(clippy::too_many_arguments)]
async fn post_token_form(
    http: &reqwest::Client,
    endpoint: &str,
    oauth: &OAuthConfig,
    form: Vec<(&str, String)>,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    auth_method: &str,
    timeout: Duration,
) -> Result<(u16, Value, String), String> {
    let mut fields = form;
    let mut request = http
        .post(endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", user_agent(oauth))
        .timeout(timeout);
    if auth_method == "client_secret_basic"
        && let (Some(id), Some(secret)) = (client_id, client_secret)
    {
        let credentials = base64_encode(format!("{id}:{secret}").as_bytes(), false, true);
        request = request.header("Authorization", format!("Basic {credentials}"));
    } else {
        if let Some(id) = client_id {
            fields.push(("client_id", id.to_owned()));
        }
        if let Some(secret) = client_secret {
            fields.push(("client_secret", secret.to_owned()));
        }
    }
    let body = fields
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let response = request
        .body(body)
        .send()
        .await
        .map_err(|error| format!("OAuth token request failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    Ok((status.as_u16(), value, text))
}

fn token_response_error(status: u16, value: &Value, text: &str) -> String {
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if text.trim().is_empty() {
                format!("HTTP {status}")
            } else {
                // Never echo raw bodies (may contain tokens); only status.
                format!("HTTP {status}")
            }
        });
    format!(
        "OAuth token request rejected (HTTP {status}): {}",
        super::content::sanitize_error(&code)
    )
}

fn parse_oauth_token(
    value: &Value,
    current: Option<&OAuthToken>,
    default_scope: Option<&str>,
) -> Result<OAuthToken, String> {
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "OAuth token response had no access_token".to_owned())?
        .to_owned();
    let refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .or_else(|| current.and_then(|token| token.refresh_token.clone()));
    let expires_in = value.get("expires_in").and_then(|number| {
        number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64))
    });
    Ok(OAuthToken {
        access_token,
        token_type: value
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| current.and_then(|token| token.token_type.clone()))
            .or_else(|| Some("Bearer".to_owned())),
        refresh_token,
        expires_in,
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| current.and_then(|token| token.scope.clone()))
            .or_else(|| default_scope.map(str::to_owned)),
        expires_at: None,
    })
}

async fn resolve_refresh_metadata(
    storage: &TokenStorage,
    server_url: &str,
    oauth: &OAuthConfig,
    http: &reqwest::Client,
    timeout: Duration,
) -> Result<Map<String, Value>, String> {
    let mut meta = storage
        .load_metadata()
        .and_then(metadata_object)
        .unwrap_or_default();
    apply_endpoint_overrides(&mut meta, oauth)?;
    if meta
        .get("token_endpoint")
        .and_then(Value::as_str)
        .is_some_and(|endpoint| !endpoint.is_empty())
    {
        if let Some(endpoint) = meta.get("token_endpoint").and_then(Value::as_str) {
            meta.insert(
                "token_endpoint".to_owned(),
                Value::String(validate_endpoint(endpoint)?),
            );
        }
        return Ok(meta);
    }
    let fetched = discover_metadata(http, server_url, oauth, timeout).await?;
    let meta_value = Value::Object(fetched.clone());
    let _ = storage.save_metadata(&meta_value);
    Ok(fetched)
}

async fn refresh_tokens(
    storage: &TokenStorage,
    server_url: &str,
    oauth: &OAuthConfig,
    client: &reqwest::Client,
    current: &OAuthToken,
    timeout: std::time::Duration,
) -> Result<OAuthToken, String> {
    let Some(refresh_token) = current
        .refresh_token
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Err(format!(
            "OAuth access token for '{}' is expired and no refresh token is stored; run `hermes mcp login {}`",
            storage.server_name(),
            storage.server_name()
        ));
    };
    let meta = resolve_refresh_metadata(storage, server_url, oauth, client, timeout).await?;
    let endpoint = meta
        .get("token_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            format!(
                "no OAuth token endpoint discovered for {}; set oauth.token_endpoint or run `hermes mcp login {}`",
                redact_url(server_url),
                storage.server_name()
            )
        })
        .and_then(validate_endpoint)?;
    let client_info = storage.load_client_info();
    let preregistered = oauth
        .client_id
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let (client_id, client_secret, auth_method) = client_endpoint_auth(oauth, client_info.as_ref());
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
    ];
    if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
        form.push(("scope", scope.to_owned()));
    }
    if !server_url.trim().is_empty() {
        form.push(("resource", server_url.to_owned()));
    }
    let (status, value, text) = post_token_form(
        client,
        &endpoint,
        oauth,
        form,
        client_id.as_deref(),
        client_secret.as_deref(),
        &auth_method,
        timeout,
    )
    .await
    .map_err(|error| format!("OAuth token refresh request failed: {error}"))?;
    if !(200..300).contains(&status) {
        let code = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(status, 400 | 401) && code == "invalid_client" && !preregistered {
            storage.poison_client_registration();
        }
        let mut message = token_response_error(status, &value, &text);
        message = message.replace(
            "OAuth token request rejected",
            "OAuth token refresh rejected",
        );
        if code == "invalid_client" {
            message.push_str(&format!(
                "; run `hermes mcp login {}` to re-authorize this client",
                storage.server_name()
            ));
        }
        return Err(message);
    }
    if !value.is_object() {
        return Err("OAuth token refresh returned invalid JSON".to_owned());
    }
    let refreshed = parse_oauth_token(&value, Some(current), oauth.scope.as_deref())?;
    storage
        .save_tokens(&refreshed)
        .map_err(|error| format!("could not persist refreshed OAuth tokens: {error}"))?;
    Ok(refreshed)
}

/// Browser or device login flow selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginFlow {
    Browser,
    Device,
}

impl LoginFlow {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("browser") => Ok(Self::Browser),
            Some("device") => Ok(Self::Device),
            Some(other) => Err(format!(
                "oauth.flow must be browser or device, got '{other}'"
            )),
        }
    }
}

/// Payload handed to the interactive prompt hook (or printed by the CLI) before the loopback
/// callback is awaited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizationPrompt {
    pub authorization_url: String,
    pub redirect_uri: String,
    pub port: u16,
    pub flow: LoginFlow,
}

pub type AuthorizationPromptFn =
    Arc<dyn Fn(&AuthorizationPrompt) -> Result<(), String> + Send + Sync>;

/// Device-flow user-code prompt payload.
#[derive(Clone, Debug, PartialEq)]
pub struct DevicePrompt {
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub user_code: String,
    pub interval: Duration,
    pub expires_in: Duration,
}

pub type DevicePromptFn = Arc<dyn Fn(&DevicePrompt) + Send + Sync>;

/// Successful login outcome. Tokens/metadata/client registration are already persisted.
#[derive(Clone, Debug)]
pub struct LoginOutcome {
    pub token: OAuthToken,
    pub metadata: Value,
    pub client_info: Value,
    pub authorization_url: Option<String>,
    pub flow: LoginFlow,
}

fn metadata_str(meta: &Map<String, Value>, key: &str) -> Option<String> {
    meta.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn cached_client_redirect(info: &Value) -> (Option<String>, Option<u16>) {
    let mut uri = None;
    let mut port = None;
    let Some(uris) = info.get("redirect_uris").and_then(Value::as_array) else {
        return (uri, port);
    };
    for raw in uris.iter().filter_map(Value::as_str) {
        let Ok(parsed) = reqwest::Url::parse(raw) else {
            continue;
        };
        let host = parsed.host_str().unwrap_or("");
        if uri.is_none() && parsed.scheme() == "https" && parsed.port().is_some() {
            uri = Some(raw.to_owned());
        }
        if port.is_none()
            && parsed.scheme() == "http"
            && parsed.path() == "/callback"
            && matches!(host, "127.0.0.1" | "localhost")
        {
            port = parsed.port();
        }
    }
    (uri, port)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_client_registration(
    storage: &TokenStorage,
    oauth: &OAuthConfig,
    meta: &Map<String, Value>,
    client_name: &str,
    redirect_uri: Option<&str>,
    redirect_uris: &[String],
    grant_types: &[&str],
    response_types: &[&str],
    http: &reqwest::Client,
    timeout: Duration,
) -> Result<Value, String> {
    let preregistered = oauth.client_id.as_deref().filter(|value| !value.is_empty());
    if let Some(client_id) = preregistered {
        let existing = storage.load_client_info();
        if let Some(existing) = &existing
            && existing.get("client_id").and_then(Value::as_str) != Some(client_id)
        {
            // Configured client changed: tokens minted under the old identity cannot refresh.
            let _ = fs::remove_file(storage.tokens_path());
        }
        let auth_method = if oauth
            .client_secret
            .as_deref()
            .is_some_and(|secret| !secret.is_empty())
        {
            "client_secret_post"
        } else {
            "none"
        };
        let mut info = json!({
            "client_id": client_id,
            "redirect_uris": redirect_uris,
            "grant_types": grant_types,
            "response_types": response_types,
            "token_endpoint_auth_method": auth_method,
        });
        if let Some(secret) = oauth
            .client_secret
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            info["client_secret"] = json!(secret);
        }
        if let Some(name) = oauth.client_name.as_deref().or(Some(client_name)) {
            info["client_name"] = json!(name);
        }
        if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
            info["scope"] = json!(scope);
        }
        if let Some(existing) = existing
            && existing.get("client_id").and_then(Value::as_str) == Some(client_id)
            && redirect_uri.is_some()
            && existing
                .get("redirect_uris")
                .and_then(Value::as_array)
                .is_some_and(|uris| {
                    uris.iter()
                        .filter_map(Value::as_str)
                        .any(|uri| Some(uri) == redirect_uri)
                })
        {
            // Same client + same redirect: preserve cached secret/grants but refresh fields.
            let mut cached = existing;
            cached["redirect_uris"] = info["redirect_uris"].clone();
            storage
                .save_client_info(&cached)
                .map_err(|error| format!("could not persist OAuth client info: {error}"))?;
            return Ok(cached);
        }
        storage
            .save_client_info(&info)
            .map_err(|error| format!("could not persist OAuth client info: {error}"))?;
        return Ok(info);
    }

    if let Some(cached) = storage.load_client_info() {
        let matches_redirect = redirect_uri.is_none_or(|expected| {
            cached
                .get("redirect_uris")
                .and_then(Value::as_array)
                .is_none_or(|uris| {
                    uris.is_empty()
                        || uris
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|uri| uri == expected)
                })
        });
        if matches_redirect {
            return Ok(cached);
        }
    }

    let endpoint = metadata_str(meta, "registration_endpoint").ok_or_else(|| {
        format!(
            "Server has no registration endpoint; configure oauth.client_id (and client_secret if required) for '{client_name}'"
        )
    })?;
    let endpoint = validate_endpoint(&endpoint)?;
    let mut body = json!({
        "client_name": oauth.client_name.as_deref().unwrap_or(client_name),
        "redirect_uris": redirect_uris,
        "grant_types": grant_types,
        "response_types": response_types,
        "token_endpoint_auth_method": if oauth.client_secret.is_some() { "client_secret_post" } else { "none" },
        "application_type": "native",
    });
    if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
        body["scope"] = json!(scope);
    }
    let response = http
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("User-Agent", user_agent(oauth))
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("OAuth client registration request failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = value
            .get("error_description")
            .or_else(|| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let detail = super::content::sanitize_error(detail);
        return Err(if matches!(status.as_u16(), 403 | 404) {
            format!(
                "'{client_name}' only allows pre-approved OAuth clients or does not support dynamic client registration (HTTP {}); add oauth.client_id (and client_secret if required), then re-run `hermes mcp login {client_name}`{}",
                status.as_u16(),
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            )
        } else {
            format!(
                "OAuth client registration rejected (HTTP {}): {detail}",
                status.as_u16()
            )
        });
    }
    if !value.is_object()
        || value
            .get("client_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err("OAuth client registration response had no client_id".to_owned());
    }
    storage
        .save_client_info(&value)
        .map_err(|error| format!("could not persist OAuth client info: {error}"))?;
    Ok(value)
}

struct CallbackResult {
    code: Option<String>,
    error: Option<String>,
    state: Option<String>,
    iss: Option<String>,
}

fn parse_redirect_query(query: &str) -> CallbackResult {
    let mut result = CallbackResult {
        code: None,
        error: None,
        state: None,
        iss: None,
    };
    for (key, value) in reqwest::Url::parse(&format!("http://localhost/?{query}"))
        .map(|url| {
            url.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        let value = Some(value).filter(|value| !value.is_empty());
        match key.as_str() {
            "code" => result.code = value,
            "error" => result.error = value,
            "state" => result.state = value,
            "iss" => result.iss = value,
            _ => {}
        }
    }
    result
}

async fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n<html><body>{body}</body></html>",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    expected_issuer: Option<&str>,
    timeout: Duration,
) -> Result<CallbackResult, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("OAuth callback timed out — no authorization code received. Ensure you completed the browser authorization flow.".to_owned());
        }
        let (mut stream, _) = tokio::time::timeout(remaining, listener.accept())
            .await
            .map_err(|_| {
                "OAuth callback timed out — no authorization code received. Ensure you completed the browser authorization flow.".to_owned()
            })?
            .map_err(|error| format!("OAuth callback listener failed: {error}"))?;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(count)) => {
                    buffer.extend_from_slice(&chunk[..count]);
                    if buffer.len() > MAX_CALLBACK_REQUEST_BYTES
                        || buffer.windows(4).any(|window| window == b"\r\n\r\n")
                    {
                        break;
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&buffer);
        let request_line = text.lines().next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        if method != "GET" {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "<h2>Method Not Allowed</h2>",
            )
            .await;
            continue;
        }
        let query = target.split_once('?').map(|(_, query)| query).unwrap_or("");
        let parsed = parse_redirect_query(query);
        if parsed.code.is_none() && parsed.error.is_none() {
            // Browser favicon/other queryless fetch: never clobber a pending flow.
            write_http_response(&mut stream, "404 Not Found", "<h2>Not Found</h2>").await;
            continue;
        }
        let Some(state) = parsed.state.as_deref() else {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "<h2>Authorization Failed</h2><p>Missing OAuth state.</p>",
            )
            .await;
            return Err("OAuth callback did not include state".to_owned());
        };
        if !bool::from(state.as_bytes().ct_eq(expected_state.as_bytes())) {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "<h2>Authorization Failed</h2><p>OAuth state mismatch.</p>",
            )
            .await;
            return Err("OAuth callback state mismatch".to_owned());
        }
        if let (Some(expected), Some(iss)) = (expected_issuer, parsed.iss.as_deref())
            && expected.trim_end_matches('/') != iss.trim_end_matches('/')
        {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "<h2>Authorization Failed</h2><p>Issuer mismatch.</p>",
            )
            .await;
            return Err("OAuth callback issuer mismatch".to_owned());
        }
        if parsed.error.is_some() {
            write_http_response(
                &mut stream,
                "200 OK",
                "<h2>Authorization Failed</h2><p>You can close this tab and return to Hermes.</p>",
            )
            .await;
        } else {
            write_http_response(
                &mut stream,
                "200 OK",
                "<h2>Authorization Successful</h2><p>You can close this tab and return to Hermes.</p>",
            )
            .await;
        }
        return Ok(parsed);
    }
}

fn resolve_redirect_uri(oauth: &OAuthConfig, port: u16, cached: &Option<String>) -> String {
    if let Some(uri) = oauth.redirect_uri.clone().filter(|value| !value.is_empty()) {
        return uri;
    }
    if let Some(uri) = cached.clone().filter(|value| !value.is_empty()) {
        return uri;
    }
    let host = oauth
        .redirect_host
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_REDIRECT_HOST);
    format!("http://{host}:{port}/callback")
}

/// Interactive browser authorization-code + PKCE login over a loopback callback listener.
///
/// `prompt` receives the fully-built authorization URL and redirect URI; tests inject a closure
/// that performs the browser redirect against the loopback callback, while a `None` hook prints
/// the URL for the operator. Tokens/client registration/metadata are persisted only after a
/// successful exchange (or rolled back when an old snapshot existed).
pub async fn login_authorization_code(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    prompt: Option<AuthorizationPromptFn>,
) -> Result<LoginOutcome, String> {
    let http = build_http_client(oauth)?;
    let meta =
        resolve_login_metadata(&http, storage, server_url, oauth, LoginFlow::Browser).await?;
    let timeout = request_timeout(oauth);
    let snapshot = storage.snapshot();
    let outcome = login_browser_inner(
        server_name,
        server_url,
        oauth,
        storage,
        &http,
        &meta,
        timeout,
        prompt,
    )
    .await;
    if outcome.is_err() {
        storage.restore(&snapshot, false);
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn login_browser_inner(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    http: &reqwest::Client,
    meta: &Map<String, Value>,
    timeout: Duration,
    prompt: Option<AuthorizationPromptFn>,
) -> Result<LoginOutcome, String> {
    let cached = storage.load_client_info();
    let cached_redirect = cached
        .as_ref()
        .map(cached_client_redirect)
        .unwrap_or((None, None));
    let bound_port = oauth
        .redirect_port
        .unwrap_or_else(|| cached_redirect.1.unwrap_or_default());
    let listener = TcpListener::bind((DEFAULT_REDIRECT_HOST, bound_port))
        .await
        .map_err(|error| {
            format!(
                "OAuth callback port {bound_port} is already in use ({error}); close any other in-progress login or set a free oauth.redirect_port"
            )
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("could not read callback listener port: {error}"))?
        .port();
    let cached_uri = if oauth.redirect_port.is_none() && oauth.redirect_uri.is_none() {
        cached_redirect.0
    } else {
        None
    };
    let redirect_uri = resolve_redirect_uri(oauth, port, &cached_uri);
    let redirect_uris = vec![redirect_uri.clone()];
    let client_info = ensure_client_registration(
        storage,
        oauth,
        meta,
        server_name,
        Some(&redirect_uri),
        &redirect_uris,
        &["authorization_code", "refresh_token"],
        &["code"],
        http,
        timeout,
    )
    .await?;
    let client_id = client_info
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "OAuth client registration has no client_id".to_owned())?
        .to_owned();
    let auth_endpoint = metadata_str(meta, "authorization_endpoint")
        .ok_or_else(|| "no OAuth authorization endpoint discovered".to_owned())?;
    let auth_endpoint = validate_endpoint(&auth_endpoint)?;
    let verifier = random_token();
    let challenge = pkce_s256(&verifier);
    let state = random_token();
    let mut url = reqwest::Url::parse(&auth_endpoint)
        .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &client_id);
        query.append_pair("redirect_uri", &redirect_uri);
        query.append_pair("state", &state);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
        if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
            query.append_pair("scope", scope);
        }
        if !server_url.trim().is_empty() {
            query.append_pair("resource", server_url);
        }
    }
    let authorization_url = url.to_string();
    let prompt_payload = AuthorizationPrompt {
        authorization_url: authorization_url.clone(),
        redirect_uri: redirect_uri.clone(),
        port,
        flow: LoginFlow::Browser,
    };
    if let Some(handler) = prompt.as_ref() {
        handler(&prompt_payload)?;
    } else {
        eprintln!(
            "\n  MCP OAuth: authorization required.\n  Open this URL in your browser:\n\n    {}\n",
            redact_url(&authorization_url)
        );
    }
    let expected_issuer = metadata_str(meta, "issuer");
    let callback = wait_for_callback(
        listener,
        &state,
        expected_issuer.as_deref(),
        callback_timeout(oauth),
    )
    .await?;
    if let Some(error) = callback.error.as_deref() {
        return Err(format!(
            "OAuth authorization failed: {}",
            super::content::sanitize_error(error)
        ));
    }
    let code = callback
        .code
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "OAuth callback did not include an authorization code".to_owned())?;
    let token_endpoint = metadata_str(meta, "token_endpoint")
        .ok_or_else(|| "no OAuth token endpoint discovered".to_owned())?;
    let token_endpoint = validate_endpoint(&token_endpoint)?;
    let (client_id_auth, client_secret, auth_method) =
        client_endpoint_auth(oauth, Some(&client_info));
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.clone()),
        ("code_verifier", verifier.clone()),
    ];
    if !server_url.trim().is_empty() {
        form.push(("resource", server_url.to_owned()));
    }
    let (status, value, text) = post_token_form(
        http,
        &token_endpoint,
        oauth,
        form,
        client_id_auth.as_deref().or(Some(&client_id)),
        client_secret.as_deref(),
        &auth_method,
        timeout,
    )
    .await?;
    if !(200..300).contains(&status) {
        let code_err = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(status, 400 | 401) && code_err == "invalid_client" && oauth.client_id.is_none()
        {
            storage.poison_client_registration();
        }
        return Err(token_response_error(status, &value, &text));
    }
    if !value.is_object() {
        return Err("OAuth token exchange returned invalid JSON".to_owned());
    }
    let token = parse_oauth_token(&value, None, oauth.scope.as_deref())?;
    storage
        .save_tokens(&token)
        .map_err(|error| format!("could not persist OAuth tokens: {error}"))?;
    Ok(LoginOutcome {
        token,
        metadata: Value::Object(meta.clone()),
        client_info,
        authorization_url: Some(authorization_url),
        flow: LoginFlow::Browser,
    })
}

fn positive_seconds(value: Option<&Value>, label: &str) -> Result<f64, String> {
    let number = value
        .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|v| v as f64)))
        .ok_or_else(|| format!("Device authorization has invalid {label}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err(format!("Device authorization has invalid {label}"));
    }
    Ok(number)
}

/// RFC 8628 device authorization login with injectable endpoints and poll interval handling.
pub async fn login_device(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    prompt: Option<DevicePromptFn>,
) -> Result<LoginOutcome, String> {
    let http = build_http_client(oauth)?;
    let meta = resolve_login_metadata(&http, storage, server_url, oauth, LoginFlow::Device).await?;
    let timeout = request_timeout(oauth);
    let snapshot = storage.snapshot();
    let outcome = login_device_inner(
        server_name,
        server_url,
        oauth,
        storage,
        &http,
        &meta,
        timeout,
        prompt,
    )
    .await;
    if outcome.is_err() {
        storage.restore(&snapshot, false);
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn login_device_inner(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    http: &reqwest::Client,
    meta: &Map<String, Value>,
    timeout: Duration,
    prompt: Option<DevicePromptFn>,
) -> Result<LoginOutcome, String> {
    let redirect_uri = oauth
        .redirect_uri
        .clone()
        .unwrap_or_else(|| format!("http://{}:8420/callback", DEFAULT_REDIRECT_HOST));
    let client_info = ensure_client_registration(
        storage,
        oauth,
        meta,
        server_name,
        None,
        &[redirect_uri],
        &[DEVICE_GRANT, "refresh_token"],
        &[],
        http,
        timeout,
    )
    .await?;
    let client_id = client_info
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "OAuth client registration has no client_id".to_owned())?
        .to_owned();
    let device_endpoint = metadata_str(meta, "device_authorization_endpoint").ok_or_else(|| {
        "Server does not advertise device authorization; use --flow browser if supported".to_owned()
    })?;
    let device_endpoint = validate_endpoint(&device_endpoint)?;
    let token_endpoint = metadata_str(meta, "token_endpoint")
        .ok_or_else(|| "no OAuth token endpoint discovered".to_owned())?;
    let token_endpoint = validate_endpoint(&token_endpoint)?;
    let (client_id_auth, client_secret, auth_method) =
        client_endpoint_auth(oauth, Some(&client_info));
    let mut form = Vec::new();
    if !server_url.trim().is_empty() {
        form.push(("resource", server_url.to_owned()));
    }
    if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
        form.push(("scope", scope.to_owned()));
    }
    if auth_method == "client_secret_basic"
        && let (Some(id), Some(secret)) = (client_id_auth.as_deref(), client_secret.as_deref())
    {
        let credentials = base64_encode(format!("{id}:{secret}").as_bytes(), false, true);
        let body = form
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let response = http
            .post(&device_endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .header("Authorization", format!("Basic {credentials}"))
            .header("User-Agent", user_agent(oauth))
            .timeout(timeout)
            .body(body)
            .send()
            .await
            .map_err(|error| format!("Device authorization request failed: {error}"))?;
        return finish_device_flow(
            response,
            http,
            server_name,
            server_url,
            oauth,
            storage,
            meta,
            &client_info,
            client_id_auth.as_deref().or(Some(&client_id)),
            client_secret.as_deref(),
            &auth_method,
            &token_endpoint,
            timeout,
            prompt,
        )
        .await;
    }
    form.push(("client_id", client_id.clone()));
    if let Some(secret) = client_secret.as_deref() {
        form.push(("client_secret", secret.to_owned()));
    }
    let body = form
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let response = http
        .post(&device_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", user_agent(oauth))
        .timeout(timeout)
        .body(body)
        .send()
        .await
        .map_err(|error| format!("Device authorization request failed: {error}"))?;
    finish_device_flow(
        response,
        http,
        server_name,
        server_url,
        oauth,
        storage,
        meta,
        &client_info,
        Some(&client_id),
        client_secret.as_deref(),
        &auth_method,
        &token_endpoint,
        timeout,
        prompt,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_device_flow(
    response: reqwest::Response,
    http: &reqwest::Client,
    _server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    meta: &Map<String, Value>,
    client_info: &Value,
    auth_client_id: Option<&str>,
    client_secret: Option<&str>,
    auth_method: &str,
    token_endpoint: &str,
    timeout: Duration,
    prompt: Option<DevicePromptFn>,
) -> Result<LoginOutcome, String> {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() || !value.is_object() {
        return Err(
            token_response_error(status.as_u16(), &value, &text).replace(
                "OAuth token request rejected",
                "Device authorization failed",
            ),
        );
    }
    let get_str = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    };
    let device_code = get_str("device_code")
        .ok_or_else(|| "Device authorization is missing device_code".to_owned())?;
    let user_code = get_str("user_code")
        .ok_or_else(|| "Device authorization is missing user_code".to_owned())?;
    let verification_uri = get_str("verification_uri")
        .or_else(|| get_str("verification_url"))
        .ok_or_else(|| "Device authorization is missing verification_uri".to_owned())?;
    let verification_uri_complete = get_str("verification_uri_complete");
    let interval_secs = positive_seconds(value.get("interval"), "interval").unwrap_or(5.0);
    let expires_in_secs = positive_seconds(value.get("expires_in"), "expires_in")?;
    let configured_deadline = oauth
        .timeout
        .map(|value| value.as_secs_f64())
        .unwrap_or(DEFAULT_CALLBACK_TIMEOUT_SECS);
    let deadline_secs = expires_in_secs.min(configured_deadline).max(0.05);
    let interval = Duration::from_secs_f64(interval_secs.max(0.01));
    let expires_in = Duration::from_secs_f64(expires_in_secs);
    let payload = DevicePrompt {
        verification_uri: verification_uri.clone(),
        verification_uri_complete: verification_uri_complete.clone(),
        user_code: user_code.clone(),
        interval,
        expires_in,
    };
    if let Some(handler) = prompt.as_ref() {
        handler(&payload);
    } else {
        eprintln!(
            "\n  MCP OAuth: open {} on any device.\n  Code: {user_code}\n  Waiting for approval...\n",
            redact_url(
                verification_uri_complete
                    .as_deref()
                    .unwrap_or(&verification_uri)
            )
        );
    }
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_secs);
    let mut poll_interval = interval;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < poll_interval {
            return Err("Device authorization expired before approval; run login again".to_owned());
        }
        tokio::time::sleep(poll_interval).await;
        let mut token_form = vec![
            ("grant_type", DEVICE_GRANT.to_owned()),
            ("device_code", device_code.clone()),
        ];
        if !server_url.trim().is_empty() {
            token_form.push(("resource", server_url.to_owned()));
        }
        let (status, value, _text) = post_token_form(
            http,
            token_endpoint,
            oauth,
            token_form,
            auth_client_id,
            client_secret,
            auth_method,
            timeout,
        )
        .await?;
        if (200..300).contains(&status) {
            if !value.is_object() {
                return Err("Device token response is not a JSON object".to_owned());
            }
            let token = parse_oauth_token(&value, None, oauth.scope.as_deref())
                .map_err(|_| "Device token response has no access_token".to_owned())?;
            storage
                .save_client_info(client_info)
                .map_err(|error| format!("could not persist OAuth client info: {error}"))?;
            storage
                .save_tokens(&token)
                .map_err(|error| format!("could not persist OAuth tokens: {error}"))?;
            return Ok(LoginOutcome {
                token,
                metadata: Value::Object(meta.clone()),
                client_info: client_info.clone(),
                authorization_url: verification_uri_complete.or(Some(verification_uri)),
                flow: LoginFlow::Device,
            });
        }
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match error.as_str() {
            "authorization_pending" => continue,
            "slow_down" => {
                poll_interval =
                    (poll_interval + Duration::from_secs(5)).min(Duration::from_secs_f64(60.0));
                continue;
            }
            "access_denied" => {
                return Err("Device authorization failed: access_denied".to_owned());
            }
            "expired_token" => {
                return Err("Device authorization failed: expired_token".to_owned());
            }
            other => {
                let safe = if other.is_empty() || other.len() > 64 {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status} ({})", super::content::sanitize_error(other))
                };
                return Err(format!("Device authorization failed: {safe}"));
            }
        }
    }
}

/// Return a valid bearer token for `server_url`, refreshing an expired token when possible.
/// `force_refresh` retries a refresh after a 401 even when the local expiry is still in the future.
pub async fn access_token(
    storage: &TokenStorage,
    server_url: &str,
    oauth: &OAuthConfig,
    client: &reqwest::Client,
    timeout: std::time::Duration,
    force_refresh: bool,
) -> Result<String, String> {
    let current = storage.load_tokens().ok_or_else(|| {
        format!(
            "OAuth token not found for '{}' at {}; run `hermes mcp login {}` to authorize this server (tokens are stored at {})",
            storage.server_name(),
            storage.server_name(),
            storage.tokens_path().display(),
            storage.tokens_path().display()
        )
    })?;
    let expired = current.is_expired(now_unix(), 30.0);
    if !expired && !force_refresh {
        return Ok(current.access_token);
    }
    if current
        .refresh_token
        .as_deref()
        .is_some_and(|value| !value.is_empty())
    {
        let refreshed =
            refresh_tokens(storage, server_url, oauth, client, &current, timeout).await?;
        return Ok(refreshed.access_token);
    }
    if !expired && force_refresh {
        return Ok(current.access_token);
    }
    Err(format!(
        "OAuth access token for '{}' is expired and has no refresh token; run `hermes mcp login {}`",
        storage.server_name(),
        storage.server_name()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_filename_matches_upstream_shape() {
        assert_eq!(safe_filename("my server/v1"), "my_server_v1");
        assert_eq!(safe_filename("___"), "default");
        assert_eq!(safe_filename("a.b"), "a_b");
    }

    #[test]
    fn redacts_url_credentials_and_token_queries() {
        let shown = redact_url("https://user:pass@example.test/mcp?token=SECRET&region=eu");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(!shown.contains("pass"), "{shown}");
        assert!(shown.contains("region=eu"), "{shown}");
    }
}
