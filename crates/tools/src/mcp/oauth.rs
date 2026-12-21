//! Bounded MCP OAuth token storage and refresh.
//!
//! Ports the on-disk contract of upstream `tools/mcp/oauth.py::HermesTokenStorage`:
//! `HERMES_HOME/mcp-tokens/<safe-server-name>.json` (tokens), `.client.json` (client
//! registration), `.meta.json` (authorization-server metadata), written atomically at 0600
//! under a 0700 directory. Absolute `expires_at` stamps survive restarts.
//!
//! The interactive browser/device authorization-code flow, PKCE callback listener, dynamic
//! client registration and issuer binding are intentionally not ported; pre-provisioned token
//! files (from a login performed with upstream Hermes or another MCP OAuth client) are loaded
//! and refreshed via the `refresh_token` grant.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::config::OAuthConfig;

pub const TOKEN_DIR: &str = "mcp-tokens";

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

async fn discover_token_endpoint(
    client: &reqwest::Client,
    server_url: &str,
    timeout: std::time::Duration,
) -> Result<String, String> {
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
    let mut authorization_servers: Vec<String> = Vec::new();
    // Protected-resource metadata may point at a split-host authorization server.
    if let Ok(response) = client
        .get(format!("{origin}/.well-known/oauth-protected-resource"))
        .timeout(timeout)
        .send()
        .await
        && response.status().is_success()
        && let Ok(value) = response.json::<Value>().await
        && let Some(servers) = value.get("authorization_servers").and_then(Value::as_array)
    {
        authorization_servers.extend(servers.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let mut bases = authorization_servers;
    bases.push(origin);
    for base in bases {
        for suffix in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let candidate = format!("{}{}", base.trim_end_matches('/'), suffix);
            if let Ok(response) = client.get(&candidate).timeout(timeout).send().await
                && response.status().is_success()
                && let Ok(value) = response.json::<Value>().await
                && let Some(endpoint) = value.get("token_endpoint").and_then(Value::as_str)
            {
                return validate_endpoint(endpoint);
            }
        }
    }
    Err(format!(
        "no OAuth token endpoint discovered for {}; set oauth.token_endpoint or run `hermes mcp login`",
        redact_url(server_url)
    ))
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
    let endpoint = if let Some(endpoint) = oauth.token_endpoint.as_deref() {
        validate_endpoint(endpoint)?
    } else if let Some(endpoint) = storage.load_metadata().and_then(|meta| {
        meta.get("token_endpoint")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }) {
        validate_endpoint(&endpoint)?
    } else {
        discover_token_endpoint(
            client,
            server_url,
            timeout.min(std::time::Duration::from_secs(10)),
        )
        .await?
    };
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
    ];
    if let Some(client_id) = oauth.client_id.as_deref().filter(|value| !value.is_empty()) {
        form.push(("client_id", client_id.to_owned()));
    }
    if let Some(client_secret) = oauth
        .client_secret
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        form.push(("client_secret", client_secret.to_owned()));
    }
    if let Some(scope) = oauth.scope.as_deref().filter(|value| !value.is_empty()) {
        form.push(("scope", scope.to_owned()));
    }
    let body = form
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut request = client
        .post(&endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header(
            "User-Agent",
            oauth
                .user_agent
                .clone()
                .unwrap_or_else(|| format!("Hermes-Agent/{}", env!("CARGO_PKG_VERSION"))),
        )
        .timeout(timeout)
        .body(body);
    request = request.header("Accept", "application/json");
    let response = request
        .send()
        .await
        .map_err(|error| format!("OAuth token refresh request failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let code = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| status.to_string());
        return Err(format!(
            "OAuth token refresh rejected (HTTP {}): {}",
            status.as_u16(),
            super::content::sanitize_error(&code)
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("OAuth token refresh returned invalid JSON: {error}"))?;
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "OAuth token refresh response had no access_token".to_owned())?
        .to_owned();
    let refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .or_else(|| current.refresh_token.clone());
    let expires_in = value.get("expires_in").and_then(|number| {
        number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64))
    });
    let refreshed = OAuthToken {
        access_token,
        token_type: value
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| current.token_type.clone())
            .or_else(|| Some("Bearer".to_owned())),
        refresh_token,
        expires_in,
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| current.scope.clone()),
        expires_at: None,
    };
    storage
        .save_tokens(&refreshed)
        .map_err(|error| format!("could not persist refreshed OAuth tokens: {error}"))?;
    Ok(refreshed)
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
            "OAuth token not found for '{}' at {}; authorize this server first (tokens are stored at {})",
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
