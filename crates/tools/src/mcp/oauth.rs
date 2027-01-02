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
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::config::OAuthConfig;
use super::port_lease::{
    FilePinnedPortLeaseStore, PinnedPortGuard, PinnedPortLeaseStore, PortLeaseError,
    acquire_first_free_port, new_port_lease_owner,
};

pub const TOKEN_DIR: &str = "mcp-tokens";
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const DEFAULT_REDIRECT_HOST: &str = "127.0.0.1";
pub const CIMD_CLIENT_METADATA_URL: &str =
    "https://nousresearch.github.io/hermes-agent/docs/oauth/client-metadata.json";
pub const CIMD_PORTS: [u16; 5] = [27890, 27891, 27892, 27893, 27894];
const CIMD_REDIRECT_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];
const ISS_OMITTING_ISSUERS: [&str; 1] = ["https://api.figma.com"];
const ORIGIN_ISS_ISSUERS: [&str; 1] = ["https://auth.monday.com/mcp"];
const FIGMA_DCR_CLIENT_NAME: &str = "Claude Code";
const FIGMA_DEFAULT_SCOPE: &str = "mcp:connect";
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
    /// Authorization-server issuer that granted this refresh token (never sent on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hermes_issuer: Option<String>,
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
    loaded_issuer: Arc<Mutex<Option<String>>>,
    bound_issuer: Arc<Mutex<Option<String>>>,
}

/// Upstream name for the same store.
pub type HermesTokenStorage = TokenStorage;

impl TokenStorage {
    pub fn new(server_name: impl Into<String>, hermes_home: Option<&Path>) -> Self {
        let server_name = server_name.into();
        let dir = resolve_home(hermes_home).join(TOKEN_DIR);
        Self {
            server_name,
            dir,
            loaded_issuer: Arc::new(Mutex::new(None)),
            bound_issuer: Arc::new(Mutex::new(None)),
        }
    }

    /// Record the discovered authorization-server issuer stamped on future token writes.
    pub fn bind_issuer(&self, issuer: Option<&str>) {
        *self
            .bound_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = issuer
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
    }

    /// Issuer recorded in the token file last read from disk (never a wire field).
    pub fn loaded_issuer(&self) -> Option<String> {
        self.loaded_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Backfill `hermes_issuer` onto a token file written before issuer binding existed.
    pub fn stamp_issuer(&self, issuer: &str) -> io::Result<()> {
        let Some(mut value) = Self::read_json(&self.tokens_path()) else {
            return Ok(());
        };
        let Some(object) = value.as_object_mut() else {
            return Ok(());
        };
        if object
            .get("hermes_issuer")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        {
            return Ok(());
        }
        object.insert("hermes_issuer".to_owned(), json!(issuer));
        let text = serde_json::to_vec(&value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.tokens_path(), &text)?;
        *self
            .loaded_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(issuer.to_owned());
        Ok(())
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Profile home that owns this token store (`<profile>/mcp-tokens`).
    pub(crate) fn profile_home(&self) -> PathBuf {
        self.dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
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

    /// Quarantined token wrapper written when a refresh is terminally rejected.
    pub fn quarantine_path(&self) -> PathBuf {
        self.dir.join(format!(
            "{}.quarantine.json",
            safe_filename(&self.server_name)
        ))
    }

    /// Cross-process advisory refresh fence (`create_new` lock file, stale after 120s).
    pub fn refresh_fence_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.refresh.lock", safe_filename(&self.server_name)))
    }

    pub fn has_cached_tokens(&self) -> bool {
        self.tokens_path().is_file()
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantine_path().is_file()
    }

    /// Inspect the quarantine record without touching the raw token file.
    pub fn load_quarantine(&self) -> Option<Value> {
        let value = Self::read_json(&self.quarantine_path())?;
        value.is_object().then_some(value)
    }

    /// Move the stored token file into `.quarantine.json` with a sanitized reason. Returns
    /// `true` when a token file was quarantined. The reason is metadata only and is capped.
    pub fn quarantine_tokens(&self, reason: &str) -> io::Result<bool> {
        let tokens_path = self.tokens_path();
        if !tokens_path.is_file() {
            return Ok(false);
        }
        let token = Self::read_json(&tokens_path).unwrap_or(Value::Null);
        let reason: String = super::content::sanitize_error(reason)
            .chars()
            .take(240)
            .collect();
        let record = json!({
            "reason": reason,
            "quarantined_at": now_unix(),
            "token": token,
        });
        let text = serde_json::to_vec(&record)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.quarantine_path(), &text)?;
        let _ = fs::remove_file(&tokens_path);
        *self
            .loaded_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(true)
    }

    pub fn clear_quarantine(&self) {
        let _ = fs::remove_file(self.quarantine_path());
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
            hermes_issuer: string_field("hermes_issuer"),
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
        let bound = self
            .bound_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(object) = payload.as_object_mut()
            && let Some(issuer) = bound
        {
            object.insert("hermes_issuer".to_owned(), json!(issuer));
            *self
                .loaded_issuer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(issuer);
        }
        let text = serde_json::to_vec(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        write_private(&self.tokens_path(), &text)?;
        // A fresh grant supersedes any prior quarantine marker.
        self.clear_quarantine();
        Ok(())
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
            self.quarantine_path(),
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
                self.quarantine_path(),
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
            Some(self.quarantine_path()),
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
        object.remove("hermes_issuer");
        if let Ok(text) = serde_json::to_vec(&value) {
            let _ = write_private(&self.tokens_path(), &text);
        }
        *self
            .loaded_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
        let parsed = reqwest::Url::parse(trimmed).ok();
        let origin_only = parsed.as_ref().map(|url| {
            let host = url.host_str().unwrap_or_default();
            let mut origin = format!("{}://{host}", url.scheme());
            if let Some(port) = url.port() {
                origin.push_str(&format!(":{port}"));
            }
            origin
        });
        let path = parsed
            .as_ref()
            .map(|url| url.path().trim_matches('/').to_owned())
            .unwrap_or_default();
        let mut candidates: Vec<String> = Vec::new();
        if let Some(origin_only) = &origin_only {
            if path.is_empty() {
                candidates.push(format!(
                    "{origin_only}/.well-known/oauth-authorization-server"
                ));
                candidates.push(format!("{origin_only}/.well-known/openid-configuration"));
            } else {
                // RFC 8414 §3.1 path insertion: origin well-known + advertised path.
                candidates.push(format!(
                    "{origin_only}/.well-known/oauth-authorization-server/{path}"
                ));
                candidates.push(format!("{trimmed}/.well-known/openid-configuration"));
            }
        }
        candidates.push(format!("{trimmed}/.well-known/oauth-authorization-server"));
        candidates.push(format!("{trimmed}/.well-known/openid-configuration"));
        candidates.dedup();
        for candidate in candidates {
            let Ok(response) = client
                .get(&candidate)
                .header("User-Agent", &ua)
                .header("Accept", "application/json")
                .timeout(timeout)
                .send()
                .await
            else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let response_url = response.url().to_string();
            let Ok(value) = response.json::<Value>().await else {
                continue;
            };
            let Some(map) = value.as_object() else {
                continue;
            };
            if !map
                .get("token_endpoint")
                .and_then(Value::as_str)
                .is_some_and(|endpoint| !endpoint.is_empty())
            {
                continue;
            }
            let issuer = map.get("issuer").and_then(Value::as_str).unwrap_or("");
            if !metadata_issuer_allowed(issuer, &base, &response_url) {
                continue;
            }
            discovered = Some(map.clone());
            break;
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

/// Percent-decode the two braces Entra's URL serialization encodes (`{` / `}` -> `%7B` / `%7D`).
fn decode_issuer(text: &str) -> String {
    text.replace("%7B", "{")
        .replace("%7b", "{")
        .replace("%7D", "}")
        .replace("%7d", "}")
}

fn entra_issuer_template_matches(issuer: &str, advertised: &str) -> bool {
    let advertised = advertised.trim_end_matches('/');
    if !matches!(
        advertised,
        "https://login.microsoftonline.com/common/v2.0"
            | "https://login.microsoftonline.com/organizations/v2.0"
    ) {
        return false;
    }
    decode_issuer(issuer).trim_end_matches('/')
        == "https://login.microsoftonline.com/{tenantid}/v2.0"
}

/// Whether an authorization-server metadata document's `issuer` is acceptable for the advertised
/// authorization-server identifier (RFC 8414 §3.3 exact match plus upstream's narrow quirks:
/// root trailing-slash tolerance, origin-issued path-scoped documents served from the RFC 8414
/// derived well-known URL, and Entra's `{tenantid}` template for its two multi-tenant front doors).
pub fn metadata_issuer_allowed(issuer: &str, advertised: &str, response_url: &str) -> bool {
    let issuer = issuer.trim();
    if issuer.is_empty() {
        return true;
    }
    if issuer == advertised {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(advertised) else {
        return false;
    };
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        // Root issuers differing only by a trailing slash name the same server (Otter.ai).
        if issuer.trim_end_matches('/') == advertised.trim_end_matches('/') {
            return true;
        }
    } else if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || path.contains("..")
    {
        return false;
    } else {
        let host = parsed.host_str().unwrap_or_default();
        let mut origin = format!("{}://{host}", parsed.scheme());
        if let Some(port) = parsed.port() {
            origin.push_str(&format!(":{port}"));
        }
        let derived = format!("{origin}/.well-known/oauth-authorization-server/{path}");
        if response_url == derived && issuer.trim_end_matches('/') == origin {
            return true;
        }
    }
    entra_issuer_template_matches(issuer, advertised)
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
        hermes_issuer: None,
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

/// Rescue the refresh token that granted a stored token to one issuer.
fn issuers_match(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    if left.trim_end_matches('/') != right.trim_end_matches('/') {
        return false;
    }
    // Only root issuers differing by a trailing slash are equivalent; path-scoped issuers must
    // match exactly (RFC 8414 §3.3 + upstream issuer-binding rule).
    let path = |url: &str| {
        reqwest::Url::parse(url)
            .ok()
            .map(|parsed| parsed.path().trim_matches('/').to_owned())
            .unwrap_or_default()
    };
    path(left).is_empty() && path(right).is_empty()
}

/// Whether a redirect `iss` names the discovered issuer in a tolerated other shape:
/// - path-scoped Monday issuer whose redirect carries its bare origin;
/// - concrete Entra tenant endpoint for the `{tenantid}` template;
///
/// Otherwise exact (root trailing-slash tolerant only).
fn redirect_iss_matches(expected: &str, actual: &str) -> bool {
    if issuers_match(expected.trim(), actual.trim()) {
        return true;
    }
    let expected = expected.trim();
    let actual = actual.trim();
    if let Ok(parsed) = reqwest::Url::parse(expected) {
        let host = parsed.host_str().unwrap_or_default();
        let mut origin = format!("{}://{host}", parsed.scheme());
        if let Some(port) = parsed.port() {
            origin.push_str(&format!(":{port}"));
        }
        if ORIGIN_ISS_ISSUERS.contains(&expected.trim_end_matches('/'))
            && actual.trim_end_matches('/') == origin
        {
            return true;
        }
    }
    if decode_issuer(expected).trim_end_matches('/')
        == "https://login.microsoftonline.com/{tenantid}/v2.0"
    {
        let decoded = decode_issuer(actual);
        let trimmed = decoded.trim_end_matches('/');
        if let Some(rest) = trimmed.strip_prefix("https://login.microsoftonline.com/")
            && let Some(tenant) = rest.strip_suffix("/v2.0")
            && !tenant.is_empty()
            && !tenant.contains('/')
        {
            return true;
        }
    }
    false
}

const REFRESH_FENCE_STALE_SECS: f64 = 120.0;

/// Advisory cross-process refresh fence; dropped (file removed) when the refresh finishes.
struct RefreshFence {
    path: PathBuf,
}

impl Drop for RefreshFence {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl TokenStorage {
    fn fence_is_stale(path: &Path, now: f64) -> bool {
        let Ok(text) = fs::read_to_string(path) else {
            return true;
        };
        let timestamp = text
            .lines()
            .nth(1)
            .and_then(|line| line.trim().parse::<f64>().ok());
        match timestamp {
            Some(stamp) if stamp.is_finite() => now - stamp > REFRESH_FENCE_STALE_SECS,
            // Unreadable/legacy fence: fall back to file mtime.
            _ => fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| now - elapsed.as_secs_f64() > REFRESH_FENCE_STALE_SECS)
                .unwrap_or(true),
        }
    }

    /// Try to take the advisory refresh fence. `Ok(None)` means another live process owns it.
    fn try_acquire_refresh_fence(&self) -> Result<Option<RefreshFence>, String> {
        let path = self.refresh_fence_path();
        if let Some(parent) = path.parent() {
            tighten_dir(parent)
                .map_err(|error| format!("could not create OAuth token directory: {error}"))?;
        }
        for _ in 0..2 {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = writeln!(file, "{}\n{}", std::process::id(), now_unix());
                    return Ok(Some(RefreshFence { path }));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if Self::fence_is_stale(&path, now_unix()) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    return Ok(None);
                }
                Err(error) => {
                    return Err(format!(
                        "could not acquire OAuth refresh fence at {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        Ok(None)
    }
}

fn token_changed(current: &OAuthToken, disk: &OAuthToken) -> bool {
    disk.access_token != current.access_token
        || disk.refresh_token != current.refresh_token
        || disk.expires_at != current.expires_at
}

#[allow(clippy::too_many_arguments)]
async fn refresh_tokens(
    storage: &TokenStorage,
    server_url: &str,
    oauth: &OAuthConfig,
    client: &reqwest::Client,
    current: &OAuthToken,
    timeout: std::time::Duration,
) -> Result<OAuthToken, String> {
    let fence = match storage.try_acquire_refresh_fence()? {
        Some(fence) => fence,
        None => {
            // Another process is refreshing: adopt a peer-rotated token from disk when valid.
            if let Some(disk) = storage.load_tokens()
                && token_changed(current, &disk)
                && !disk.is_expired(now_unix(), 30.0)
            {
                return Ok(disk);
            }
            return Err(format!(
                "OAuth token refresh for '{}' is already in progress in another process; retry after it finishes",
                storage.server_name()
            ));
        }
    };
    // Re-read under the fence: a peer may have persisted a newer token generation.
    let current = match storage.load_tokens() {
        Some(disk) if token_changed(current, &disk) => {
            if !disk.is_expired(now_unix(), 30.0) {
                drop(fence);
                return Ok(disk);
            }
            disk
        }
        _ => current.clone(),
    };
    let current = &current;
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
    let meta_issuer = metadata_str(&meta, "issuer");
    if let Some(issuer) = meta_issuer.as_deref() {
        let stored = current
            .hermes_issuer
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(stored) = stored {
            if !issuers_match(stored, issuer) {
                // Never send a refresh token minted by a different authorization server.
                storage.strip_refresh_token();
                return Err(format!(
                    "OAuth authorization server issuer changed for '{}'; dropped the stored refresh token rather than sending it to a different issuer. Run `hermes mcp login {}`",
                    storage.server_name(),
                    storage.server_name()
                ));
            }
        } else if let Err(error) = storage.stamp_issuer(issuer) {
            let _ = error;
        }
        storage.bind_issuer(Some(issuer));
    }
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
        let terminal = matches!(status, 400 | 401 | 403)
            && matches!(
                code.as_str(),
                "invalid_grant"
                    | "invalid_token"
                    | "invalid_client"
                    | "unauthorized_client"
                    | "access_denied"
            );
        if terminal {
            let reason = format!("HTTP {status}: {code}");
            let _ = storage.quarantine_tokens(&reason);
        }
        let mut message = token_response_error(status, &value, &text);
        message = message.replace(
            "OAuth token request rejected",
            "OAuth token refresh rejected",
        );
        if terminal {
            message.push_str(&format!(
                "; stored OAuth tokens for '{}' were quarantined — run `hermes mcp login {}` to re-authorize this server",
                storage.server_name(),
                storage.server_name()
            ));
        } else if code == "invalid_client" {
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

/// Injectable paste-the-redirect-URL fallback for headless/remote sessions. Returns `Ok(None)`
/// when no input is available (caller keeps waiting on the loopback listener) or `Ok(Some(raw))`
/// with a full redirect URL or `code=...&state=...` query body.
pub type PasteCallbackFn = Arc<
    dyn Fn(
            &AuthorizationPrompt,
        ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>
        + Send
        + Sync,
>;

/// True when the URL is usable as a CIMD `client_id`: HTTPS with a non-root path, no userinfo,
/// fragment or dot segments (draft-ietf-oauth-client-id-metadata-document §3).
pub fn is_valid_cimd_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        return false;
    }
    // Check the raw path too: URL parsing normalizes dot segments away before `path()`.
    let raw_path = url
        .trim()
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|index| &rest[index..]))
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    if raw_path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return false;
    }
    !path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

/// Whether a config is eligible to present a CIMD document (before checking server support):
/// no pinned client identity/secret/name, loopback redirect host, no pinned redirect, no cached
/// registration, not disabled/rejected, and the document URL is valid.
pub fn cimd_eligible(
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    cached_client: Option<&Value>,
) -> bool {
    if oauth.cimd == Some(false) {
        return false;
    }
    let url = oauth
        .client_metadata_url
        .as_deref()
        .unwrap_or(CIMD_CLIENT_METADATA_URL);
    if !is_valid_cimd_url(url) {
        return false;
    }
    if oauth.client_id.is_some()
        || oauth.client_secret.is_some()
        || oauth.client_name.is_some()
        || oauth.redirect_uri.is_some()
        || oauth.redirect_port.is_some()
    {
        return false;
    }
    let host = oauth
        .redirect_host
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_REDIRECT_HOST);
    if !CIMD_REDIRECT_HOSTS.contains(&host) {
        return false;
    }
    if cached_client.is_some() || storage.cimd_rejected() {
        return false;
    }
    let metadata = storage.load_metadata();
    if let Some(metadata) = metadata
        && metadata
            .get("client_id_metadata_document_supported")
            .and_then(Value::as_bool)
            != Some(true)
    {
        return false;
    }
    true
}

fn figma_remote_mcp(server_name: &str, server_url: &str) -> bool {
    let url = server_url.trim().to_ascii_lowercase();
    if let Ok(parsed) = reqwest::Url::parse(&url) {
        let host = parsed.host_str().unwrap_or_default();
        if host == "mcp.figma.com" || (host == "figma.com" && parsed.path().contains("/mcp")) {
            return true;
        }
        if server_name.to_ascii_lowercase().contains("figma") && host.contains("figma") {
            return true;
        }
        return false;
    }
    server_name.to_ascii_lowercase().contains("figma")
}

/// Provider-specific OAuth defaults (Figma DCR allowlist / scope). Explicit config wins.
pub fn apply_oauth_provider_defaults(
    oauth: &OAuthConfig,
    server_name: &str,
    server_url: &str,
) -> OAuthConfig {
    let mut effective = oauth.clone();
    if figma_remote_mcp(server_name, server_url) {
        if effective.client_name.is_none() {
            effective.client_name = Some(FIGMA_DCR_CLIENT_NAME.to_owned());
        }
        if effective.scope.is_none() {
            effective.scope = Some(FIGMA_DEFAULT_SCOPE.to_owned());
        }
    }
    effective
}

/// Parse one pasted redirect (full URL, `?query`, or bare `code=...&state=...`) into callback
/// fields. Unparseable junk fails cleanly without echoing the input (it may carry a code).
pub fn parse_pasted_redirect(input: &str) -> Result<CallbackResult, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Pasted OAuth redirect was empty".to_owned());
    }
    let query = if let Ok(url) = reqwest::Url::parse(trimmed) {
        url.query().unwrap_or("").to_owned()
    } else {
        trimmed
            .strip_prefix('?')
            .unwrap_or(trimmed)
            .split_once('#')
            .map(|(head, _)| head)
            .unwrap_or_else(|| trimmed.strip_prefix('?').unwrap_or(trimmed))
            .to_owned()
    };
    let parsed = parse_redirect_query(&query);
    if parsed.code.is_none() && parsed.error.is_none() {
        return Err("Could not parse pasted input as an OAuth redirect — ignoring.".to_owned());
    }
    Ok(parsed)
}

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

/// Injectable monotonic clock and sleeper for RFC 8628 device-code polling. Production uses
/// [`SystemDevicePollSeam`]; tests inject a deterministic fake that advances virtual time without
/// real sleeps.
#[async_trait]
pub trait DevicePollSeam: Send + Sync {
    fn elapsed(&self) -> Duration;
    async fn sleep(&self, duration: Duration);
}

/// Real-time device polling seam anchored when constructed.
#[derive(Clone, Copy, Debug)]
pub struct SystemDevicePollSeam {
    start: Instant,
}

impl Default for SystemDevicePollSeam {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemDevicePollSeam {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

#[async_trait]
impl DevicePollSeam for SystemDevicePollSeam {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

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

/// Actionable DCR refusal messages matching upstream `humanize_oauth_registration_error`
/// (404 = provider has no RFC 7591 registration, typical for Google hosted MCP servers; 403 =
/// allowlisted/pre-approved clients, with Figma's exact `client_name` quirk called out).
/// Actionable provider-specific hints for token/registration/device failures. Returns `None`
/// when the message is already actionable (for example the 403/404 DCR refusals produced by
/// [`registration_failure_message`]) or unrecognized, so callers keep the original text.
pub fn humanize_oauth_error(server_name: &str, server_url: &str, message: &str) -> Option<String> {
    let sanitized = super::content::sanitize_error(message);
    let bounded: String = sanitized.chars().take(400).collect();
    let lower = bounded.to_ascii_lowercase();
    if lower.contains("does not support automatic client registration")
        || lower.contains("only allows pre-approved oauth clients")
        || lower.contains("figma's remote mcp")
        || lower.contains("client id metadata document")
    {
        return None;
    }
    let figma = figma_remote_mcp(server_name, server_url);
    let guidance = if lower.contains("oauth token request rejected") {
        let code = lower
            .rsplit_once("): ")
            .map(|(_, tail)| tail)
            .unwrap_or(lower.as_str())
            .split(|ch: char| ch.is_whitespace() || ch == ';')
            .next()
            .unwrap_or("")
            .to_owned();
        match code.as_str() {
            "invalid_client" if figma => format!(
                "the provider rejected this OAuth client. Figma only accepts allowlisted client names; clear oauth.client_id/client_secret or set client_name to \"{FIGMA_DCR_CLIENT_NAME}\" and run `hermes mcp login {server_name}`."
            ),
            "invalid_client" => format!(
                "the provider rejected this OAuth client. Check oauth.client_id/oauth.client_secret under mcp_servers.{server_name}, or clear them and run `hermes mcp login {server_name}` to register a new client."
            ),
            "invalid_grant" => format!(
                "the authorization code, refresh token or redirect URI was rejected. Run `hermes mcp login {server_name}` to authorize again."
            ),
            "invalid_scope" => format!(
                "the provider rejected the requested OAuth scope. Check oauth.scope under mcp_servers.{server_name}."
            ),
            "unauthorized_client" => {
                "this OAuth client is not authorized for the requested grant. Configure a pre-registered oauth.client_id/oauth.client_secret or use a supported flow.".to_owned()
            }
            "unsupported_grant_type" => {
                "the provider does not support this OAuth grant type.".to_owned()
            }
            "access_denied" => format!(
                "the authorization server denied the request. Run `hermes mcp login {server_name}` and approve the requested access."
            ),
            "invalid_token" => format!(
                "the provider rejected the stored authorization token. Run `hermes mcp login {server_name}` to authorize again."
            ),
            "login_required" | "consent_required" | "interaction_required" => format!(
                "the authorization server requires an interactive login. Run `hermes mcp login {server_name}` and approve the request."
            ),
            "temporarily_unavailable" | "server_error" => format!(
                "the authorization server is temporarily unavailable. Retry `hermes mcp login {server_name}` in a moment."
            ),
            "invalid_request" => format!(
                "the authorization server rejected the token request. Check oauth.client_id / oauth.client_secret and oauth.redirect_uri under mcp_servers.{server_name}."
            ),
            _ => return None,
        }
    } else if lower.contains("device authorization failed") {
        if lower.contains("expired_token") {
            format!(
                "the device code expired before approval. Run `hermes mcp login {server_name} --flow device` again."
            )
        } else if lower.contains("access_denied") {
            format!(
                "the device authorization was denied. Run `hermes mcp login {server_name} --flow device` and approve the code."
            )
        } else {
            return None;
        }
    } else if lower.contains("oauth client registration rejected") {
        if lower.contains("invalid_redirect_uri") {
            format!(
                "the provider rejected the OAuth redirect URI. Check oauth.redirect_uri / oauth.redirect_port under mcp_servers.{server_name}."
            )
        } else if lower.contains("invalid_client_metadata") {
            format!(
                "the provider rejected the OAuth client metadata. Check oauth.client_name / oauth.scope under mcp_servers.{server_name}, or configure a pre-registered client."
            )
        } else {
            format!(
                "the provider rejected automatic client registration. Configure a pre-registered client with oauth.client_id/oauth.client_secret under mcp_servers.{server_name}, or supply a provider-allowed oauth.client_name."
            )
        }
    } else if lower.contains("registration response had no client_id") {
        format!(
            "the provider's client registration response had no client_id. Configure a pre-registered client with oauth.client_id/oauth.client_secret under mcp_servers.{server_name}."
        )
    } else {
        return None;
    };
    Some(format!("{bounded} — {guidance}"))
}

fn registration_failure_message(
    server_name: &str,
    server_url: &str,
    status: u16,
    detail: &str,
) -> String {
    match status {
        404 => format!(
            "'{server_name}' does not support automatic client registration — the registration request returned 404 (typical for Google's hosted Gmail/Drive MCP servers and other providers without RFC 7591 dynamic client registration). Create an OAuth client for this provider and add it under config.yaml as `oauth: {{client_id: ..., client_secret: ...}}`, then re-run:\n  hermes mcp login {server_name}"
        ),
        403 if figma_remote_mcp(server_name, server_url) => format!(
            "'{server_name}' is Figma's remote MCP — DCR is allowlisted by exact client_name (\"{}\" and \"{}\" work; most other names 403). Hermes defaults to client_name: \"{}\" automatically. If you set oauth.client_name yourself, change it to one of those, or clear it and re-run:\n  hermes mcp login {server_name}",
            FIGMA_DCR_CLIENT_NAME, "Codex", FIGMA_DCR_CLIENT_NAME
        ),
        403 => format!(
            "'{server_name}' only allows pre-approved OAuth clients — it rejected client registration (403), so no browser flow can start. Options: set oauth.client_name to a name the provider allowlists, add a pre-registered client (oauth: {{client_id: ..., client_secret: ...}}), or use the provider's stdio / API-key / local server instead."
        ),
        _ => format!("OAuth client registration rejected (HTTP {status}): {detail}"),
    }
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
    server_url: &str,
    redirect_uri: Option<&str>,
    redirect_uris: &[String],
    grant_types: &[&str],
    response_types: &[&str],
    http: &reqwest::Client,
    timeout: Duration,
    force_secret_post: bool,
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
        "token_endpoint_auth_method": if oauth.client_secret.is_some() || force_secret_post { "client_secret_post" } else { "none" },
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
        return Err(registration_failure_message(
            client_name,
            server_url,
            status.as_u16(),
            &detail,
        ));
    }
    if !value.is_object()
        || value
            .get("client_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err("OAuth client registration response had no client_id".to_owned());
    }
    let mut value = value;
    if let Some(object) = value.as_object_mut() {
        if let Some(issuer) = metadata_str(meta, "issuer") {
            object.insert("issuer".to_owned(), json!(issuer));
        }
        if force_secret_post
            && !object
                .get("token_endpoint_auth_method")
                .and_then(Value::as_str)
                .is_some_and(|method| !method.is_empty())
        {
            object.insert(
                "token_endpoint_auth_method".to_owned(),
                json!("client_secret_post"),
            );
        }
    }
    storage
        .save_client_info(&value)
        .map_err(|error| format!("could not persist OAuth client info: {error}"))?;
    Ok(value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackResult {
    pub code: Option<String>,
    pub error: Option<String>,
    pub state: Option<String>,
    pub iss: Option<String>,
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

fn validate_callback_fields(
    parsed: &CallbackResult,
    expected_state: &str,
    expected_issuer: Option<&str>,
    require_iss: bool,
) -> Result<(), String> {
    let Some(state) = parsed.state.as_deref() else {
        return Err("OAuth callback did not include state".to_owned());
    };
    if !bool::from(state.as_bytes().ct_eq(expected_state.as_bytes())) {
        return Err("OAuth callback state mismatch".to_owned());
    }
    if let Some(expected) = expected_issuer.filter(|value| !value.trim().is_empty()) {
        match parsed
            .iss
            .as_deref()
            .map(str::trim)
            .filter(|iss| !iss.is_empty())
        {
            Some(iss) => {
                if !redirect_iss_matches(expected, iss) {
                    return Err("OAuth callback issuer mismatch".to_owned());
                }
            }
            None => {
                // RFC 9207: when metadata advertises `iss` support, missing `iss` is rejected
                // except for the documented Figma omission.
                if require_iss && !ISS_OMITTING_ISSUERS.contains(&expected.trim_end_matches('/')) {
                    return Err("OAuth callback did not include issuer (iss)".to_owned());
                }
            }
        }
    }
    Ok(())
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    expected_issuer: Option<&str>,
    require_iss: bool,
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
        if let Err(error) =
            validate_callback_fields(&parsed, expected_state, expected_issuer, require_iss)
        {
            let body = if error.contains("state") {
                "<h2>Authorization Failed</h2><p>OAuth state mismatch.</p>"
            } else {
                "<h2>Authorization Failed</h2><p>Issuer mismatch.</p>"
            };
            write_http_response(&mut stream, "400 Bad Request", body).await;
            return Err(error);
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

#[allow(clippy::too_many_arguments)]
async fn wait_for_callback_or_paste(
    listener: Option<TcpListener>,
    expected_state: &str,
    expected_issuer: Option<&str>,
    require_iss: bool,
    timeout: Duration,
    prompt: &AuthorizationPrompt,
    paste: Option<PasteCallbackFn>,
) -> Result<CallbackResult, String> {
    let has_listener = listener.is_some();
    let listener_future = async {
        match listener {
            Some(listener) => {
                wait_for_callback(
                    listener,
                    expected_state,
                    expected_issuer,
                    require_iss,
                    timeout,
                )
                .await
            }
            None => std::future::pending::<Result<CallbackResult, String>>().await,
        }
    };
    tokio::pin!(listener_future);
    if let Some(paste_fn) = paste {
        let paste_future = async {
            match (paste_fn)(prompt).await {
                Ok(Some(input)) => {
                    let parsed = parse_pasted_redirect(&input)?;
                    validate_callback_fields(
                        &parsed,
                        expected_state,
                        expected_issuer,
                        require_iss,
                    )?;
                    Ok(parsed)
                }
                Ok(None) => std::future::pending::<Result<CallbackResult, String>>().await,
                Err(error) => Err(error),
            }
        };
        tokio::pin!(paste_future);
        tokio::select! {
            result = &mut listener_future => result,
            result = &mut paste_future => result,
        }
    } else if has_listener {
        listener_future.await
    } else {
        Err("No OAuth callback receiver is available (loopback listener is disabled and no callback relay was provided)".to_owned())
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

fn percent_decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_segment_key(segment: &str) -> String {
    let key = segment
        .split_once('=')
        .map(|(key, _)| key)
        .unwrap_or(segment);
    percent_decode_component(key)
}

fn query_segment_value(segment: &str) -> String {
    let value = segment
        .split_once('=')
        .map(|(_, value)| value)
        .unwrap_or("");
    percent_decode_component(value)
}

/// Join generated OAuth parameters onto a discovered authorization endpoint without clobbering
/// vendor query parameters or raw encoding: single-value generated fields replace existing fields
/// of the same name, distinct `resource` values are kept (an identical one is deduplicated), and
/// the endpoint fragment is preserved.
fn build_authorization_url(
    endpoint: &str,
    generated: &[(String, String)],
) -> Result<String, String> {
    reqwest::Url::parse(endpoint.trim())
        .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
    let (before_fragment, fragment) = match endpoint.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (endpoint, None),
    };
    let (base, existing_query) = match before_fragment.split_once('?') {
        Some((base, query)) => (base, query),
        None => (before_fragment, ""),
    };
    let mut segments: Vec<String> = existing_query
        .split('&')
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect();
    for (key, value) in generated {
        let encoded = format!("{}={}", percent_encode(key), percent_encode(value));
        if key == "resource" {
            let duplicate = segments.iter().any(|segment| {
                query_segment_key(segment) == "resource" && query_segment_value(segment) == *value
            });
            if !duplicate {
                segments.push(encoded);
            }
        } else {
            segments.retain(|segment| query_segment_key(segment) != *key);
            segments.push(encoded);
        }
    }
    let mut url = base.to_owned();
    if !segments.is_empty() {
        url.push('?');
        url.push_str(&segments.join("&"));
    }
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    Ok(url)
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
    login_authorization_code_with_paste(server_name, server_url, oauth, storage, prompt, None).await
}

/// Browser login with an injectable paste-the-redirect-URL fallback racing the loopback listener
/// (headless/remote sessions). Whichever terminal callback arrives first wins.
pub async fn login_authorization_code_with_paste(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    prompt: Option<AuthorizationPromptFn>,
    paste: Option<PasteCallbackFn>,
) -> Result<LoginOutcome, String> {
    login_authorization_code_with_paste_inner(
        server_name,
        server_url,
        oauth,
        storage,
        prompt,
        paste,
        true,
    )
    .await
}

/// Shared browser login implementation. `bind_loopback = false` is used for
/// session-backed remote callbacks where `oauth.redirect_uri` is client-owned and the
/// callback is relayed through the paste channel.
#[allow(clippy::too_many_arguments)]
pub(super) async fn login_authorization_code_with_paste_inner(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    prompt: Option<AuthorizationPromptFn>,
    paste: Option<PasteCallbackFn>,
    bind_loopback: bool,
) -> Result<LoginOutcome, String> {
    let effective = apply_oauth_provider_defaults(oauth, server_name, server_url);
    let http = build_http_client(&effective)?;
    let meta =
        resolve_login_metadata(&http, storage, server_url, &effective, LoginFlow::Browser).await?;
    let timeout = request_timeout(&effective);
    let snapshot = storage.snapshot();
    let outcome = login_browser_inner(
        server_name,
        server_url,
        &effective,
        storage,
        &http,
        &meta,
        timeout,
        prompt,
        paste,
        bind_loopback,
    )
    .await;
    if outcome.is_err() {
        storage.restore(&snapshot, false);
    }
    outcome
}

async fn bind_callback_listener(
    storage: &TokenStorage,
    oauth: &OAuthConfig,
    cached_port: Option<u16>,
    prefer_cimd_ports: bool,
) -> Result<(TcpListener, u16, Option<PinnedPortGuard>), String> {
    let leases: Arc<dyn PinnedPortLeaseStore> = Arc::new(FilePinnedPortLeaseStore::new());
    let profile_home = storage.profile_home();
    let owner = new_port_lease_owner();
    let now = now_unix();
    let ttl_secs = (callback_timeout(oauth).as_secs_f64() + 60.0).max(60.0);
    let _ = leases.sweep(&profile_home, now);
    let bind_std = |port: u16| -> io::Result<std::net::TcpListener> {
        let listener = std::net::TcpListener::bind((DEFAULT_REDIRECT_HOST, port))?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    };
    if prefer_cimd_ports {
        let selected = acquire_first_free_port(
            Arc::clone(&leases),
            &profile_home,
            &owner,
            now,
            ttl_secs,
            &CIMD_PORTS,
            bind_std,
        )
        .map_err(|error| format!("could not reserve a CIMD callback port: {error}"))?;
        if let Some((port, listener, guard)) = selected {
            let listener = TcpListener::from_std(listener)
                .map_err(|error| format!("could not adopt callback listener: {error}"))?;
            return Ok((listener, port, Some(guard)));
        }
    }
    let bound_port = oauth.redirect_port.or(cached_port).unwrap_or_default();
    let guard = if CIMD_PORTS.contains(&bound_port) {
        match leases.acquire(&profile_home, bound_port, &owner, now, ttl_secs) {
            Ok(lease) => Some(PinnedPortGuard::new(
                Arc::clone(&leases),
                &profile_home,
                bound_port,
                lease.owner,
            )),
            Err(PortLeaseError::Busy) => {
                return Err(format!(
                    "OAuth callback port {bound_port} is already in use (pinned port lease is held); close any other in-progress login or set a free oauth.redirect_port"
                ));
            }
            Err(PortLeaseError::Storage(message)) => {
                return Err(format!(
                    "could not reserve OAuth callback port {bound_port}: {}",
                    super::content::sanitize_error(&message)
                ));
            }
        }
    } else {
        None
    };
    let listener = match bind_std(bound_port) {
        Ok(listener) => listener,
        Err(error) => {
            drop(guard);
            return Err(format!(
                "OAuth callback port {bound_port} is already in use ({error}); close any other in-progress login or set a free oauth.redirect_port"
            ));
        }
    };
    let port = listener
        .local_addr()
        .map_err(|error| format!("could not read callback listener port: {error}"))?
        .port();
    let listener = TcpListener::from_std(listener)
        .map_err(|error| format!("could not adopt callback listener: {error}"))?;
    Ok((listener, port, guard))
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
    paste: Option<PasteCallbackFn>,
    bind_loopback: bool,
) -> Result<LoginOutcome, String> {
    let cached = storage.load_client_info();
    let cached_redirect = cached
        .as_ref()
        .map(cached_client_redirect)
        .unwrap_or((None, None));
    let force_secret_post = figma_remote_mcp(server_name, server_url);
    let server_supports_cimd = meta
        .get("client_id_metadata_document_supported")
        .and_then(Value::as_bool)
        == Some(true);
    let cimd_url = if cimd_eligible(oauth, storage, cached.as_ref()) && server_supports_cimd {
        Some(
            oauth
                .client_metadata_url
                .clone()
                .unwrap_or_else(|| CIMD_CLIENT_METADATA_URL.to_owned()),
        )
    } else {
        None
    };
    let (listener, port, _port_lease) = if bind_loopback {
        let (listener, port, lease) =
            bind_callback_listener(storage, oauth, cached_redirect.1, cimd_url.is_some()).await?;
        (Some(listener), Some(port), lease)
    } else {
        if oauth
            .redirect_uri
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(
                "A client-owned OAuth callback requires oauth.redirect_uri to be set".to_owned(),
            );
        }
        (None, None, None)
    };
    let used_cimd = cimd_url.is_some() && port.is_some_and(|port| CIMD_PORTS.contains(&port));
    let cimd_url = cimd_url.filter(|_| used_cimd);
    if cimd_url.is_some() {
        // Self-hosted deployments serve the saved document from their own origin; publish the
        // matching document automatically whenever a login actually presents CIMD.
        let _ = super::cimd::publish_profile_document_for_config(&storage.profile_home(), oauth);
    }
    let cached_uri = if oauth.redirect_port.is_none() && oauth.redirect_uri.is_none() {
        cached_redirect.0
    } else {
        None
    };
    let redirect_uri = resolve_redirect_uri(oauth, port.unwrap_or_default(), &cached_uri);
    let client_info = if let Some(cimd_url) = cimd_url.as_deref() {
        json!({
            "client_id": cimd_url,
            "redirect_uris": [redirect_uri.clone()],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "application_type": "native",
        })
    } else {
        let redirect_uris = vec![redirect_uri.clone()];
        ensure_client_registration(
            storage,
            oauth,
            meta,
            server_name,
            server_url,
            Some(&redirect_uri),
            &redirect_uris,
            &["authorization_code", "refresh_token"],
            &["code"],
            http,
            timeout,
            force_secret_post,
        )
        .await?
    };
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
    let mut generated = vec![
        ("response_type".to_owned(), "code".to_owned()),
        ("client_id".to_owned(), client_id.clone()),
        ("redirect_uri".to_owned(), redirect_uri.clone()),
        ("state".to_owned(), state.clone()),
        ("code_challenge".to_owned(), challenge),
        ("code_challenge_method".to_owned(), "S256".to_owned()),
    ];
    if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
        generated.push(("scope".to_owned(), scope.to_owned()));
    }
    if !server_url.trim().is_empty() {
        generated.push(("resource".to_owned(), server_url.to_owned()));
    }
    // Google issues refresh tokens only for authorization requests carrying these parameters
    // (`offline_access` MCP discovery does not advertise them); never overwrite existing values.
    let expected_issuer = metadata_str(meta, "issuer");
    let google_issuer = expected_issuer
        .as_deref()
        .and_then(|issuer| reqwest::Url::parse(issuer).ok())
        .is_some_and(|url| url.host_str() == Some("accounts.google.com"));
    if google_issuer {
        let existing: Vec<String> = auth_endpoint
            .split_once('?')
            .map(|(_, query)| query.split('&').map(query_segment_key).collect::<Vec<_>>())
            .unwrap_or_default();
        if !existing.iter().any(|key| key == "access_type") {
            generated.push(("access_type".to_owned(), "offline".to_owned()));
        }
        if !existing.iter().any(|key| key == "prompt") {
            generated.push(("prompt".to_owned(), "consent".to_owned()));
        }
    }
    let authorization_url = build_authorization_url(&auth_endpoint, &generated)?;
    let prompt_payload = AuthorizationPrompt {
        authorization_url: authorization_url.clone(),
        redirect_uri: redirect_uri.clone(),
        port: port.unwrap_or_default(),
        flow: LoginFlow::Browser,
    };
    if let Some(handler) = prompt.as_ref() {
        handler(&prompt_payload)?;
    } else {
        eprintln!(
            "\n  MCP OAuth: authorization required.\n  Open this URL in your browser:\n\n    {}\n  Or paste the redirect URL here (or the code=...&state=... portion):\n",
            redact_url(&authorization_url)
        );
    }
    let require_iss = meta
        .get("authorization_response_iss_parameter_supported")
        .and_then(Value::as_bool)
        == Some(true);
    let callback = wait_for_callback_or_paste(
        listener,
        &state,
        expected_issuer.as_deref(),
        require_iss,
        callback_timeout(oauth),
        &prompt_payload,
        paste,
    )
    .await
    .map_err(|error| {
        if let Some(cimd) = cimd_url.as_deref()
            && error.contains("timed out")
        {
            format!(
                "{error} The authorization server may have rejected Hermes' Client ID Metadata Document ({cimd}); set `cimd: false` under oauth to fall back to dynamic client registration."
            )
        } else {
            error
        }
    })?;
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
        let rejected_cimd = matches!(status, 400 | 401)
            && code_err == "invalid_client"
            && cimd_url.as_deref().is_some_and(|url| url == client_id);
        if rejected_cimd {
            storage.mark_cimd_rejected();
            storage.poison_client_registration();
            let cimd = cimd_url.as_deref().unwrap_or(CIMD_CLIENT_METADATA_URL);
            return Err(format!(
                "The authorization server rejected Hermes' Client ID Metadata Document ({cimd}); set `cimd: false` under oauth to fall back to dynamic client registration. ({})",
                token_response_error(status, &value, &text)
            ));
        }
        if matches!(status, 400 | 401) && code_err == "invalid_client" && oauth.client_id.is_none()
        {
            storage.poison_client_registration();
        }
        return Err(token_response_error(status, &value, &text));
    }
    if !value.is_object() {
        return Err("OAuth token exchange returned invalid JSON".to_owned());
    }
    storage.bind_issuer(expected_issuer.as_deref());
    let mut token = parse_oauth_token(&value, None, oauth.scope.as_deref())?;
    token.hermes_issuer = expected_issuer.clone();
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
    login_device_with_seam(
        server_name,
        server_url,
        oauth,
        storage,
        prompt,
        Arc::new(SystemDevicePollSeam::new()),
    )
    .await
}

/// Like [`login_device`] with an injectable clock/sleep seam for deterministic polling tests.
pub async fn login_device_with_seam(
    server_name: &str,
    server_url: &str,
    oauth: &OAuthConfig,
    storage: &TokenStorage,
    prompt: Option<DevicePromptFn>,
    seam: Arc<dyn DevicePollSeam>,
) -> Result<LoginOutcome, String> {
    let effective = apply_oauth_provider_defaults(oauth, server_name, server_url);
    let http = build_http_client(&effective)?;
    let meta =
        resolve_login_metadata(&http, storage, server_url, &effective, LoginFlow::Device).await?;
    let timeout = request_timeout(&effective);
    let snapshot = storage.snapshot();
    let outcome = login_device_inner(
        server_name,
        server_url,
        &effective,
        storage,
        &http,
        &meta,
        timeout,
        prompt,
        seam,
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
    seam: Arc<dyn DevicePollSeam>,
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
        server_url,
        None,
        &[redirect_uri],
        &[DEVICE_GRANT, "refresh_token"],
        &[],
        http,
        timeout,
        figma_remote_mcp(server_name, server_url),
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
            seam,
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
        seam,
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
    seam: Arc<dyn DevicePollSeam>,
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
    let deadline = Duration::from_secs_f64(deadline_secs);
    let mut poll_interval = interval;
    loop {
        let remaining = deadline.saturating_sub(seam.elapsed());
        if remaining < poll_interval {
            return Err("Device authorization expired before approval; run login again".to_owned());
        }
        seam.sleep(poll_interval).await;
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
            let mut token = parse_oauth_token(&value, None, oauth.scope.as_deref())
                .map_err(|_| "Device token response has no access_token".to_owned())?;
            let expected_issuer = metadata_str(meta, "issuer");
            storage.bind_issuer(expected_issuer.as_deref());
            token.hermes_issuer = expected_issuer;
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
        if storage.is_quarantined() {
            let reason = storage
                .load_quarantine()
                .and_then(|record| {
                    record
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .map(|reason| {
                    format!(
                        " ({})",
                        super::content::sanitize_error(&reason)
                    )
                })
                .unwrap_or_default();
            return format!(
                "OAuth tokens for '{}' were quarantined{}; run `hermes mcp login {}` to re-authorize this server",
                storage.server_name(),
                reason,
                storage.server_name()
            );
        }
        format!(
            "OAuth token not found for '{}' at {}; run `hermes mcp login {}` to authorize this server (tokens are stored at {})",
            storage.server_name(),
            storage.tokens_path().display(),
            storage.server_name(),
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

    #[test]
    fn metadata_issuer_acceptance_quirks_are_narrow() {
        let as_origin = "https://as.example";
        let advertised = "https://as.example/mcp-issuer";
        let derived = "/.well-known/oauth-authorization-server/mcp-issuer";
        assert!(metadata_issuer_allowed(
            as_origin,
            advertised,
            &format!("{as_origin}{derived}")
        ));
        // Root trailing slash tolerance (Otter.ai) works only at root.
        assert!(metadata_issuer_allowed(
            "https://otter.ai/",
            "https://otter.ai",
            "https://otter.ai/.well-known/oauth-authorization-server"
        ));
        assert!(metadata_issuer_allowed(
            "https://otter.ai",
            "https://otter.ai/",
            "https://otter.ai/.well-known/oauth-authorization-server"
        ));
        assert!(!metadata_issuer_allowed(
            "https://as.example/mcp-issuer",
            "https://as.example/mcp-issuer/",
            "https://as.example/mcp-issuer/.well-known/oauth-authorization-server"
        ));
        // Origin-issued metadata only from the exact derived RFC 8414 URL.
        assert!(!metadata_issuer_allowed(
            as_origin,
            advertised,
            &format!("{advertised}{derived}")
        ));
        assert!(!metadata_issuer_allowed(
            "https://other.example",
            advertised,
            &format!("{as_origin}{derived}")
        ));
        // Entra multi-tenant template, raw and percent-encoded.
        let entra = "https://login.microsoftonline.com";
        for advertised in [
            format!("{entra}/common/v2.0"),
            format!("{entra}/organizations/v2.0"),
        ] {
            for issuer in [
                format!("{entra}/{{tenantid}}/v2.0"),
                format!("{entra}/%7Btenantid%7D/v2.0"),
            ] {
                assert!(metadata_issuer_allowed(&issuer, &advertised, "https://x/"));
            }
        }
        assert!(!metadata_issuer_allowed(
            &format!("{entra}/{{tenantid}}/v2.0"),
            &format!("{entra}/9188f0b0-1e3a-4d8b-a2b0-3f2f55f2f6da/v2.0"),
            "https://x/"
        ));
        assert!(!metadata_issuer_allowed(
            "https://evil.example/{tenantid}/v2.0",
            &format!("{entra}/common/v2.0"),
            "https://x/"
        ));
    }

    #[test]
    fn redirect_issuer_quirks_and_figma_missing_iss() {
        assert!(redirect_iss_matches(
            "https://auth.monday.com/mcp",
            "https://auth.monday.com"
        ));
        assert!(!redirect_iss_matches(
            "https://auth.monday.com/mcp",
            "https://auth.monday.com/other"
        ));
        assert!(redirect_iss_matches(
            "https://login.microsoftonline.com/{tenantid}/v2.0",
            "https://login.microsoftonline.com/9188f0b0-1e3a-4d8b-a2b0-3f2f55f2f6da/v2.0"
        ));
        assert!(!redirect_iss_matches(
            "https://api.figma.com",
            "https://evil.example"
        ));
        let callback = CallbackResult {
            code: Some("c".to_owned()),
            error: None,
            state: Some("st".to_owned()),
            iss: None,
        };
        assert!(
            validate_callback_fields(&callback, "st", Some("https://api.figma.com"), true).is_ok()
        );
        assert!(
            validate_callback_fields(&callback, "st", Some("https://auth.example.com"), true)
                .is_err()
        );
        // When the server does not advertise RFC 9207 support, a missing iss stays valid.
        assert!(
            validate_callback_fields(&callback, "st", Some("https://auth.example.com"), false)
                .is_ok()
        );
        let wrong_iss = CallbackResult {
            iss: Some("https://evil.example".to_owned()),
            ..callback.clone()
        };
        assert!(
            validate_callback_fields(&wrong_iss, "st", Some("https://api.figma.com"), true)
                .is_err()
        );
    }

    #[test]
    fn cimd_url_validation_and_eligibility() {
        assert!(is_valid_cimd_url(CIMD_CLIENT_METADATA_URL));
        for bad in [
            "http://example.com/cimd.json",
            "https://example.com/",
            "https://example.com/cimd.json#frag",
            "https://user:pw@example.com/cimd.json",
            "https://example.com/./cimd.json",
            "https://example.com/../cimd.json",
        ] {
            assert!(!is_valid_cimd_url(bad), "{bad}");
        }
        let home = tempfile::tempdir().unwrap();
        let storage = TokenStorage::new("srv", Some(home.path()));
        assert!(cimd_eligible(&OAuthConfig::default(), &storage, None));
        let disabled = OAuthConfig {
            cimd: Some(false),
            ..Default::default()
        };
        assert!(!cimd_eligible(&disabled, &storage, None));
        let pinned = OAuthConfig {
            client_id: Some("preregistered".to_owned()),
            ..Default::default()
        };
        assert!(!cimd_eligible(&pinned, &storage, None));
        let redirect = OAuthConfig {
            redirect_port: Some(49399),
            ..Default::default()
        };
        assert!(!cimd_eligible(&redirect, &storage, None));
        storage
            .save_metadata(&json!({
                "issuer": "https://as.example",
                "token_endpoint": "https://as.example/token",
                "client_id_metadata_document_supported": false
            }))
            .unwrap();
        assert!(!cimd_eligible(&OAuthConfig::default(), &storage, None));
        storage
            .save_metadata(&json!({
                "issuer": "https://as.example",
                "token_endpoint": "https://as.example/token",
                "client_id_metadata_document_supported": true
            }))
            .unwrap();
        assert!(cimd_eligible(&OAuthConfig::default(), &storage, None));
        storage.mark_cimd_rejected();
        assert!(!cimd_eligible(&OAuthConfig::default(), &storage, None));
    }

    #[test]
    fn pasted_redirect_parser_accepts_full_url_and_bare_query() {
        let full = parse_pasted_redirect(
            "http://127.0.0.1:1/callback?code=abc123&state=st&iss=https%3A%2F%2Fas.example",
        )
        .unwrap();
        assert_eq!(full.code.as_deref(), Some("abc123"));
        assert_eq!(full.state.as_deref(), Some("st"));
        assert_eq!(full.iss.as_deref(), Some("https://as.example"));
        let bare = parse_pasted_redirect("?code=xyz&state=s2").unwrap();
        assert_eq!(bare.code.as_deref(), Some("xyz"));
        assert_eq!(bare.state.as_deref(), Some("s2"));
        let none = parse_pasted_redirect("code=xyz&state=s3").unwrap();
        assert_eq!(none.code.as_deref(), Some("xyz"));
        assert!(parse_pasted_redirect("https://example.test/callback").is_err());
        assert!(parse_pasted_redirect("").is_err());
    }

    #[test]
    fn registration_refusal_messages_are_provider_actionable() {
        let not_found = registration_failure_message(
            "gmail",
            "https://gmailmcp.googleapis.com/mcp",
            404,
            "not found",
        );
        assert!(
            not_found.contains("does not support automatic client registration"),
            "{not_found}"
        );
        assert!(not_found.contains("hermes mcp login gmail"), "{not_found}");

        let figma =
            registration_failure_message("figma", "https://mcp.figma.com/mcp", 403, "forbidden");
        assert!(figma.contains("Claude Code"), "{figma}");
        assert!(figma.contains("client_name"), "{figma}");

        let generic = registration_failure_message(
            "other",
            "https://mcp.example.test/mcp",
            403,
            "forbidden secret-body",
        );
        assert!(generic.contains("pre-approved OAuth clients"), "{generic}");
        assert!(!generic.contains("secret-body"), "{generic}");

        let other_status = registration_failure_message(
            "other",
            "https://mcp.example.test/mcp",
            500,
            "server error",
        );
        assert!(
            other_status.contains("OAuth client registration rejected (HTTP 500)"),
            "{other_status}"
        );
    }

    #[test]
    fn humanizer_adds_actionable_guidance_for_token_and_registration_errors() {
        let grant = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth token request rejected (HTTP 400): invalid_grant",
        )
        .unwrap();
        assert!(grant.contains("invalid_grant"), "{grant}");
        assert!(grant.contains("hermes mcp login remote"), "{grant}");
        let client = humanize_oauth_error(
            "figma",
            "https://mcp.figma.com/mcp",
            "OAuth token request rejected (HTTP 401): invalid_client",
        )
        .unwrap();
        assert!(client.contains("Claude Code"), "{client}");
        let scope = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth token request rejected (HTTP 400): invalid_scope",
        )
        .unwrap();
        assert!(scope.contains("oauth.scope"), "{scope}");
        let redirect = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth client registration rejected (HTTP 400): invalid_redirect_uri",
        )
        .unwrap();
        assert!(redirect.contains("redirect_uri"), "{redirect}");
        let missing_client = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth client registration response had no client_id",
        )
        .unwrap();
        assert!(
            missing_client.contains("pre-registered"),
            "{missing_client}"
        );
        let expired = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "Device authorization failed: expired_token",
        )
        .unwrap();
        assert!(expired.contains("--flow device"), "{expired}");
        // Already-actionable DCR refusals and unknown errors are left untouched.
        assert!(
            humanize_oauth_error(
                "gmail",
                "https://gmailmcp.googleapis.com/mcp",
                "'gmail' does not support automatic client registration — ...",
            )
            .is_none()
        );
        assert!(
            humanize_oauth_error("remote", "https://mcp.example.test/mcp", "network timeout",)
                .is_none()
        );
        let invalid_token = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth token request rejected (HTTP 401): invalid_token",
        )
        .unwrap();
        assert!(
            invalid_token.contains("hermes mcp login remote"),
            "{invalid_token}"
        );
        let unavailable = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth token request rejected (HTTP 503): temporarily_unavailable",
        )
        .unwrap();
        assert!(
            unavailable.contains("temporarily unavailable"),
            "{unavailable}"
        );
        let login_required = humanize_oauth_error(
            "remote",
            "https://mcp.example.test/mcp",
            "OAuth token request rejected (HTTP 400): login_required",
        )
        .unwrap();
        assert!(
            login_required.contains("interactive login"),
            "{login_required}"
        );
    }
}
