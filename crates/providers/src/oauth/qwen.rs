//! Qwen OAuth (Qwen CLI token file) runtime credentials, refresh and status, as upstream
//! `hermes_cli/auth_qwen.py`.
//!
//! Qwen CLI stores `~/.qwen/oauth_creds.json`. The Hermes pool entry borrows that file
//! (`manual:qwen_cli`); refresh rotates the file in place so the CLI and Hermes stay in sync.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::AuthError;
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const CLIENT_ID: &str = "f0304373b74a44d2b584a3fb70ca9e56";
pub const TOKEN_URL: &str = "https://chat.qwen.ai/api/v1/oauth2/token";
pub const DEFAULT_BASE_URL: &str = "https://portal.qwen.ai/v1";
pub const REFRESH_SKEW_SECONDS: f64 = 120.0;
pub const POOL_SOURCE: &str = "manual:qwen_cli";
pub const DISCONTINUED: &str = "Qwen OAuth was discontinued on 2026-04-15 and current Qwen CLI no longer creates ~/.qwen/oauth_creds.json. Pick an API-key provider in `hermes model` instead: Alibaba Cloud (Token Plan), Alibaba Cloud (Coding Plan) or Qwen Cloud.";

fn failure(message: impl Into<String>, code: impl Into<String>) -> AuthError {
    AuthError {
        message: message.into(),
        code: Some(code.into()),
        terminal: false,
    }
}

/// `_qwen_cli_auth_path`, with a test override (`HERMES_QWEN_CLI_AUTH_PATH`).
pub fn auth_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HERMES_QWEN_CLI_AUTH_PATH")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return path;
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".qwen").join("oauth_creds.json")
}

/// The token endpoint (loopback tests override `HERMES_QWEN_OAUTH_TOKEN_URL` or `QWEN_OAUTH_TOKEN_URL`).
pub fn token_url() -> String {
    ["HERMES_QWEN_OAUTH_TOKEN_URL", "QWEN_OAUTH_TOKEN_URL"]
        .into_iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| TOKEN_URL.to_owned())
}

/// The inference base URL (`HERMES_QWEN_BASE_URL` overrides the default).
pub fn base_url() -> String {
    std::env::var("HERMES_QWEN_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

/// Read the Qwen CLI credentials JSON object.
pub fn read_tokens(path: &Path) -> Result<Map<String, Value>, AuthError> {
    if !path.exists() {
        return Err(failure(
            format!("Qwen CLI credentials not found. {DISCONTINUED}"),
            "qwen_auth_missing",
        ));
    }
    let text = fs::read_to_string(path).map_err(|error| {
        failure(
            format!(
                "Failed to read Qwen CLI credentials from {}: {error}",
                path.display()
            ),
            "qwen_auth_read_failed",
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: Value = serde_json::from_str(text).map_err(|_| {
        failure(
            format!("Invalid Qwen CLI credentials in {}.", path.display()),
            "qwen_auth_invalid",
        )
    })?;
    value.as_object().cloned().ok_or_else(|| {
        failure(
            format!("Invalid Qwen CLI credentials in {}.", path.display()),
            "qwen_auth_invalid",
        )
    })
}

/// Atomically write the Qwen credentials file with owner-only permissions (sorted keys).
pub fn save_tokens(path: &Path, tokens: &Map<String, Value>) -> Result<(), AuthError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|error| {
        failure(
            format!("Failed to save Qwen CLI credentials: {error}"),
            "qwen_auth_save_failed",
        )
    })?;
    let mut sorted: std::collections::BTreeMap<&String, &Value> = std::collections::BTreeMap::new();
    for (key, value) in tokens {
        sorted.insert(key, value);
    }
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|error| {
        failure(
            format!("Failed to save Qwen CLI credentials: {error}"),
            "qwen_auth_save_failed",
        )
    })?;
    serde_json::to_writer_pretty(&mut file, &sorted).map_err(|error| {
        failure(
            format!("Failed to save Qwen CLI credentials: {error}"),
            "qwen_auth_save_failed",
        )
    })?;
    file.write_all(b"\n").map_err(|error| {
        failure(
            format!("Failed to save Qwen CLI credentials: {error}"),
            "qwen_auth_save_failed",
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600));
    }
    file.persist(path).map_err(|error| {
        failure(
            format!("Failed to save Qwen CLI credentials: {}", error.error),
            "qwen_auth_save_failed",
        )
    })?;
    Ok(())
}

/// `_qwen_access_token_is_expiring`; a missing/corrupt expiry counts as expired.
pub fn is_expiring(expiry_date_ms: Option<i64>, skew_seconds: f64, now_ms: i64) -> bool {
    let Some(expiry) = expiry_date_ms else {
        return true;
    };
    now_ms + (skew_seconds.max(0.0) * 1000.0) as i64 >= expiry
}

/// `_refresh_qwen_cli_tokens` against an explicit URL, without saving.
pub async fn refresh_tokens_with(
    url: &str,
    tokens: &Map<String, Value>,
    timeout_seconds: f64,
) -> Result<Map<String, Value>, AuthError> {
    let refresh_token = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            failure(
                format!("Qwen OAuth refresh token missing. {DISCONTINUED}"),
                "qwen_refresh_token_missing",
            )
        })?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_seconds.max(5.0)))
        .build()
        .map_err(|error| {
            failure(
                format!("Qwen OAuth refresh failed: {error}"),
                "qwen_refresh_unreachable",
            )
        })?;
    let response = client
        .post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await
        .map_err(|error| {
            failure(
                format!("Qwen OAuth refresh failed: {error}"),
                "qwen_refresh_unreachable",
            )
        })?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status >= 400 {
        let temporary = status >= 500 || matches!(status, 408 | 429);
        let code = if temporary {
            "qwen_refresh_unreachable"
        } else {
            "qwen_refresh_failed"
        };
        let suffix = if body.trim().is_empty() {
            String::new()
        } else {
            format!(" Response: {}", body.trim())
        };
        return Err(failure(
            format!("Qwen OAuth refresh failed. {DISCONTINUED}{suffix}"),
            code,
        ));
    }
    let payload: Value = serde_json::from_str(&body).map_err(|_| {
        failure(
            "Qwen OAuth refresh returned invalid JSON.",
            "qwen_refresh_invalid_json",
        )
    })?;
    let payload = payload.as_object().cloned().unwrap_or_default();
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            failure(
                "Qwen OAuth refresh response missing access_token.",
                "qwen_refresh_invalid_response",
            )
        })?
        .to_owned();
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .unwrap_or(refresh_token)
        .to_owned();
    let token_type = payload
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| tokens.get("token_type").and_then(Value::as_str))
        .unwrap_or("Bearer")
        .to_owned();
    let resource_url = payload
        .get("resource_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| tokens.get("resource_url").and_then(Value::as_str))
        .unwrap_or("portal.qwen.ai")
        .to_owned();
    let expires_in = payload
        .get("expires_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(6 * 60 * 60);
    let expiry_date = chrono::Utc::now().timestamp_millis() + expires_in.max(1) * 1000;
    let mut refreshed = tokens.clone();
    refreshed.insert("access_token".into(), Value::String(access_token));
    refreshed.insert("refresh_token".into(), Value::String(refresh_token));
    refreshed.insert("token_type".into(), Value::String(token_type));
    refreshed.insert("resource_url".into(), Value::String(resource_url));
    refreshed.insert("expiry_date".into(), json!(expiry_date));
    Ok(refreshed)
}

/// Refresh the Qwen CLI tokens in memory and write them back to `path`.
pub async fn refresh_tokens(
    path: &Path,
    tokens: &Map<String, Value>,
    url: &str,
    timeout_seconds: f64,
) -> Result<Map<String, Value>, AuthError> {
    let refreshed = refresh_tokens_with(url, tokens, timeout_seconds).await?;
    save_tokens(path, &refreshed)?;
    Ok(refreshed)
}

/// Resolved Qwen runtime credentials.
#[derive(Clone, Debug, PartialEq)]
pub struct QwenCredentials {
    pub provider: String,
    pub base_url: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub resource_url: Option<String>,
    pub source: String,
}

fn expiry_ms(tokens: &Map<String, Value>) -> Option<i64> {
    tokens.get("expiry_date").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

/// `resolve_qwen_runtime_credentials` against an explicit path / token URL.
pub async fn resolve_credentials_with(
    path: &Path,
    url: &str,
    force_refresh: bool,
    refresh_if_expiring: bool,
    refresh_skew_seconds: f64,
) -> Result<QwenCredentials, AuthError> {
    let mut tokens = read_tokens(path)?;
    let should_refresh = force_refresh
        || (refresh_if_expiring
            && is_expiring(
                expiry_ms(&tokens),
                refresh_skew_seconds,
                chrono::Utc::now().timestamp_millis(),
            ));
    if should_refresh {
        tokens = refresh_tokens(path, &tokens, url, 20.0).await?;
    }
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            failure(
                format!("Qwen OAuth access token missing. {DISCONTINUED}"),
                "qwen_access_token_missing",
            )
        })?
        .to_owned();
    Ok(QwenCredentials {
        provider: "qwen-oauth".to_owned(),
        base_url: base_url(),
        access_token,
        refresh_token: tokens
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .map(str::to_owned),
        expires_at_ms: expiry_ms(&tokens),
        resource_url: tokens
            .get("resource_url")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source: "qwen-cli".to_owned(),
    })
}

/// Resolve from the default Qwen CLI auth path and token URL.
pub async fn resolve_credentials(
    force_refresh: bool,
    refresh_if_expiring: bool,
) -> Result<QwenCredentials, AuthError> {
    resolve_credentials_with(
        &auth_path(),
        &token_url(),
        force_refresh,
        refresh_if_expiring,
        REFRESH_SKEW_SECONDS,
    )
    .await
}

/// Qwen OAuth status (refresh-validating like `get_qwen_auth_status`).
pub async fn auth_status() -> (bool, Option<QwenCredentials>, Option<String>) {
    let path = auth_path();
    match resolve_credentials_with(&path, &token_url(), false, true, REFRESH_SKEW_SECONDS).await {
        Ok(credentials) => (true, Some(credentials), None),
        Err(error) => (false, None, Some(error.message)),
    }
}

/// Reconstruct a pool credential from the Qwen CLI token file plus any persisted
/// `providers.qwen-oauth` routing state. Returns `None` when no token file or stored token exists.
pub fn credential_from_state(state: Option<&Value>) -> Option<Credential> {
    let path = auth_path();
    let tokens = read_tokens(&path).ok();
    let file_token = tokens
        .as_ref()
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let state_token = state
        .and_then(|state| {
            state
                .get("tokens")
                .and_then(|tokens| tokens.get("access_token"))
                .or_else(|| state.get("access_token"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let access = file_token.or(state_token)?;
    let refresh = tokens
        .as_ref()
        .and_then(|tokens| tokens.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            state.and_then(|state| {
                state
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });
    let stored_base = state
        .and_then(|state| {
            state
                .get("base_url")
                .or_else(|| state.get("inference_base_url"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned());
    let credentials = QwenCredentials {
        provider: "qwen-oauth".to_owned(),
        base_url: stored_base.unwrap_or_else(base_url),
        access_token: access,
        refresh_token: refresh,
        expires_at_ms: tokens.as_ref().and_then(expiry_ms),
        resource_url: tokens
            .as_ref()
            .and_then(|tokens| tokens.get("resource_url"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        source: "qwen-cli".to_owned(),
    };
    let label = state
        .and_then(|state| state.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("qwen-oauth")
        .to_owned();
    Some(pool_credential(&credentials, label))
}

/// Build the pool entry `auth add qwen-oauth` mints.
pub fn pool_credential(credentials: &QwenCredentials, label: String) -> Credential {
    let mut credential = Credential::api_key(
        label,
        credentials.access_token.clone(),
        Some(credentials.base_url.clone()),
    );
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = POOL_SOURCE.to_owned();
    credential.refresh_token = credentials.refresh_token.clone();
    credential.expires_at = credentials
        .expires_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.to_rfc3339());
    credential.last_refresh = Some(chrono::Utc::now().to_rfc3339());
    credential.extra.insert(
        "provider".to_owned(),
        Value::String("qwen-oauth".to_owned()),
    );
    credential
        .extra
        .insert("client_id".to_owned(), Value::String(CLIENT_ID.to_owned()));
    credential.extra.insert(
        "auth_file".to_owned(),
        Value::String(auth_path().display().to_string()),
    );
    if let Some(resource) = &credentials.resource_url {
        credential
            .extra
            .insert("resource_url".to_owned(), Value::String(resource.clone()));
    }
    credential
}

/// Whether a pool credential belongs to the Qwen CLI OAuth login.
pub fn is_qwen_credential(credential: &Credential) -> bool {
    credential.auth_type == AUTH_TYPE_OAUTH
        && (credential.extra.get("provider").and_then(Value::as_str) == Some("qwen-oauth")
            || credential.source == POOL_SOURCE)
}

/// Refresh a pooled Qwen credential, writing the rotated pair back to the Qwen CLI file.
pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    let path = credential
        .extra
        .get("auth_file")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(auth_path);
    let mut tokens = if path.exists() {
        read_tokens(&path)?
    } else {
        let mut tokens = Map::new();
        tokens.insert(
            "refresh_token".into(),
            Value::String(credential.refresh_token.clone().unwrap_or_default()),
        );
        tokens
    };
    if tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .is_none_or(|token| token.trim().is_empty())
        && let Some(refresh) = &credential.refresh_token
    {
        tokens.insert("refresh_token".into(), Value::String(refresh.clone()));
    }
    let refreshed = refresh_tokens(&path, &tokens, &token_url(), 20.0).await?;
    let credentials = QwenCredentials {
        provider: "qwen-oauth".to_owned(),
        base_url: credential.base_url.clone().unwrap_or_else(base_url),
        access_token: refreshed
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        refresh_token: refreshed
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_at_ms: expiry_ms(&refreshed),
        resource_url: refreshed
            .get("resource_url")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source: "qwen-cli".to_owned(),
    };
    let mut updated = credential.clone();
    updated.access_token.clone_from(&credentials.access_token);
    updated.refresh_token.clone_from(&credentials.refresh_token);
    updated.expires_at = credentials
        .expires_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.to_rfc3339());
    updated.last_refresh = Some(chrono::Utc::now().to_rfc3339());
    updated.last_status = None;
    updated.last_status_at = None;
    updated.last_error_code = None;
    updated.last_error_reason = None;
    updated.last_error_message = None;
    updated.last_error_reset_at = None;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::routing::post;
    use axum::{Json, Router};

    fn tokens(access: &str, refresh: &str, expiry_ms: i64) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("access_token".into(), Value::String(access.into()));
        map.insert("refresh_token".into(), Value::String(refresh.into()));
        map.insert("expiry_date".into(), json!(expiry_ms));
        map
    }

    #[test]
    fn token_file_round_trip_bom_and_private_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested").join("oauth_creds.json");
        let map = tokens("at-1", "rt-1", 100);
        save_tokens(&path, &map).unwrap();
        let read = read_tokens(&path).unwrap();
        assert_eq!(read["access_token"], "at-1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(
            &path,
            format!("\u{feff}{}", fs::read_to_string(&path).unwrap()),
        )
        .unwrap();
        assert_eq!(read_tokens(&path).unwrap()["access_token"], "at-1");

        let missing = read_tokens(&root.path().join("missing.json")).unwrap_err();
        assert_eq!(missing.code.as_deref(), Some("qwen_auth_missing"));
        assert!(missing.message.contains("discontinued"));
    }

    #[test]
    fn expiring_checks_missing_and_skewed_expiry() {
        assert!(is_expiring(None, 120.0, 1_000_000));
        assert!(is_expiring(Some(1_000_000), 120.0, 1_000_000));
        assert!(is_expiring(Some(1_000_000 + 119_000), 120.0, 1_000_000));
        assert!(!is_expiring(Some(1_000_000 + 121_000), 120.0, 1_000_000));
    }

    #[tokio::test]
    async fn refresh_and_resolve_tokens_over_loopback() {
        let app = Router::new().route(
            "/token",
            post(|body: Bytes| async move {
                let body = String::from_utf8_lossy(&body);
                assert!(body.contains("grant_type=refresh_token"), "{body}");
                assert!(body.contains("refresh_token=rt-old"), "{body}");
                assert!(body.contains(&format!("client_id={CLIENT_ID}")), "{body}");
                Json(json!({
                    "access_token": "at-new",
                    "refresh_token": "rt-new",
                    "expires_in": 3600,
                    "resource_url": "portal.qwen.ai"
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{address}/token");
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("oauth_creds.json");
        let old = tokens("at-old", "rt-old", 0);
        save_tokens(&path, &old).unwrap();

        let refreshed = refresh_tokens_with(&url, &old, 2.0).await.unwrap();
        assert_eq!(refreshed["access_token"], "at-new");
        assert_eq!(refreshed["refresh_token"], "rt-new");
        assert!(refreshed["expiry_date"].as_i64().unwrap() > 0);

        save_tokens(&path, &old).unwrap();
        let creds = resolve_credentials_with(&path, &url, false, true, 120.0)
            .await
            .unwrap();
        assert_eq!(creds.access_token, "at-new");
        assert_eq!(creds.refresh_token.as_deref(), Some("rt-new"));
        let saved = read_tokens(&path).unwrap();
        assert_eq!(saved["access_token"], "at-new");

        let credential = pool_credential(&creds, "qwen-acct".into());
        assert!(is_qwen_credential(&credential));
        assert_eq!(credential.source, POOL_SOURCE);
        assert_eq!(
            credential.extra["auth_file"],
            auth_path().display().to_string()
        );
    }
}
