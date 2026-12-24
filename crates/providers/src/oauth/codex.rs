//! OpenAI Codex OAuth: device-code login, browser PKCE login on the fixed loopback callback,
//! and the single-use refresh grant, as upstream `hermes_cli/auth_codex.py` and
//! `hermes_cli/auth_codex_browser.py`.
#![allow(clippy::too_many_arguments)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant as StdInstant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use super::AuthError;
use super::store::{self, ActiveMode};
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const ISSUER: &str = "https://auth.openai.com";
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const BROWSER_SCOPE: &str = "openid profile email offline_access";
/// Registered with the Codex client: `http://localhost:1455/auth/callback`.
pub const BROWSER_CALLBACK_PORT: u16 = 1455;
pub const BROWSER_CALLBACK_PATH: &str = "/auth/callback";
pub const BROWSER_CALLBACK_TIMEOUT_SECONDS: f64 = 300.0;
pub const PORT_BUSY_CODE: &str = "codex_browser_port_busy";
pub const RATE_LIMITED_CODE: &str = "codex_rate_limited";
pub const DEVICE_CODE_SOURCE: &str = "manual:device_code";
pub const LOOPBACK_PKCE_SOURCE: &str = "manual:loopback_pkce";
pub const CLI_IMPORT_SOURCE: &str = "manual:codex_cli";
pub const AUTH_BODY_MAX_BYTES: usize = 1024 * 1024;

const DEVICE_POLL_MAX_SECONDS: u64 = 15 * 60;
const DEVICE_MAX_CONSECUTIVE_BLIPS: usize = 6;
const LOGIN_POST_ATTEMPTS: usize = 3;
const SSL_MARKERS: [&str; 3] = ["[SSL:", "_ssl.c", "UNEXPECTED_EOF"];

fn error(message: impl Into<String>, code: Option<&str>, terminal: bool) -> AuthError {
    AuthError {
        message: message.into(),
        code: code.map(str::to_owned),
        terminal,
    }
}

fn transport_error(err: &reqwest::Error) -> AuthError {
    let mut text = err.to_string();
    if let Some(url) = err.url() {
        text = text.replace(url.as_str(), "<codex>");
    }
    error(text, None, false)
}

/// `_ssl_interop_hint`: actionable hint for TLS middlebox failures during device login.
fn ssl_interop_hint(text: &str) -> &'static str {
    if SSL_MARKERS.iter().any(|marker| text.contains(marker)) {
        " This looks like a TLS handshake failure rather than a Codex outage: some networks reject \
         the larger TLS 1.3 ClientHello that OpenSSL 3.5+ sends by default (post-quantum hybrid \
         groups). Workaround: point OPENSSL_CONF at a config restricting Groups to classic curves \
         (x25519:secp256r1:secp384r1:x448), or test with TLS 1.2 — see the Codex note in \
         https://hermes-agent.nousresearch.com/docs/integrations/providers"
    } else {
        ""
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.ceil() as u64)
}

fn client_with(timeout_seconds: f64) -> Result<reqwest::Client, AuthError> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        15.0
    };
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .build()
        .map_err(|e| transport_error(&e))
}

async fn read_body_capped(
    mut response: reqwest::Response,
    host: &str,
) -> Result<Vec<u8>, AuthError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| transport_error(&e))? {
        if chunk.len() > AUTH_BODY_MAX_BYTES - body.len() {
            return Err(error(
                format!(
                    "Codex auth response from {host} exceeded {} KiB; refusing to parse it.",
                    AUTH_BODY_MAX_BYTES / 1024
                ),
                Some("codex_auth_response_too_large"),
                false,
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// `_codex_login_post`: one POST with two retries on transient transport errors.
async fn login_post(
    url: &str,
    form: Option<&[(&str, &str)]>,
    json_body: Option<&Value>,
    failure: (&str, &str),
) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), AuthError> {
    let client = client_with(15.0)?;
    let mut attempt = 1;
    loop {
        let mut request = client.post(url);
        if let Some(form) = form {
            request = request.form(form);
        }
        if let Some(body) = json_body {
            request = request.json(body);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let headers = response.headers().clone();
                let body = read_body_capped(response, &host_of(url)).await?;
                return Ok((status, headers, body));
            }
            Err(err) => {
                let text = err.without_url().to_string();
                if attempt == LOGIN_POST_ATTEMPTS {
                    return Err(error(
                        format!("{}: {text}{}", failure.0, ssl_interop_hint(&text)),
                        Some(failure.1),
                        false,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                attempt += 1;
            }
        }
    }
}

fn rate_limited_error(retry_after: Option<u64>, during: &str) -> AuthError {
    let wait_hint = match retry_after {
        Some(seconds) => format!(" Try again in about {seconds}s."),
        None => " Wait a minute and run the login again.".to_owned(),
    };
    error(
        format!(
            "OpenAI is rate-limiting Codex login requests (HTTP 429){during}. \
             This is a temporary throttle on OpenAI's side, not a credential problem.{wait_hint}"
        ),
        Some(RATE_LIMITED_CODE),
        false,
    )
}

/// `_codex_quota_exhausted_error`: 429 on refresh is a quota cap, not an auth fault.
fn quota_exhausted_error(retry_after: Option<u64>) -> AuthError {
    let message = match retry_after {
        Some(seconds) => format!(
            "Codex provider quota exhausted (429); retry after {seconds}s. Credentials are still valid."
        ),
        None => "Codex provider quota exhausted (429). Credentials are still valid; retry after the usage limit resets.".to_owned(),
    };
    error(message, Some(RATE_LIMITED_CODE), false)
}

/// Step 1: request a user code, retrying capped on HTTP 429 (`_codex_request_device_code`).
pub async fn request_device_code(
    issuer: &str,
    client_id: &str,
) -> Result<Map<String, Value>, AuthError> {
    let url = format!(
        "{}/api/accounts/deviceauth/usercode",
        issuer.trim_end_matches('/')
    );
    let body = json!({"client_id": client_id});
    let mut last: Option<(u16, reqwest::header::HeaderMap, Vec<u8>)> = None;
    for attempt in 1..=4usize {
        let (status, headers, bytes) = login_post(
            &url,
            None,
            Some(&body),
            (
                "Failed to request device code",
                "device_code_request_failed",
            ),
        )
        .await?;
        if status != 429 {
            last = Some((status, headers, bytes));
            break;
        }
        if attempt < 4 {
            let seconds = retry_after(&headers)
                .map(|seconds| seconds.clamp(1, 60))
                .unwrap_or((1u64 << attempt).clamp(1, 60));
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
        last = Some((status, headers, bytes));
    }
    let (status, headers, bytes) = last.expect("attempts run");
    if status == 429 {
        return Err(rate_limited_error(retry_after(&headers), ""));
    }
    if status != 200 {
        return Err(error(
            format!("Device code request returned status {status}."),
            Some("device_code_request_error"),
            false,
        ));
    }
    let mut data: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error("Device code response returned invalid JSON.", None, false))?;
    let interval = data
        .get("interval")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(5)
        .max(3);
    data["interval"] = json!(interval);
    let missing = ["user_code", "device_auth_id"]
        .iter()
        .any(|key| data[*key].as_str().is_none_or(str::is_empty));
    if missing {
        return Err(error(
            "Device code response missing required fields.",
            Some("device_code_incomplete"),
            false,
        ));
    }
    data.as_object()
        .cloned()
        .ok_or_else(|| error("Device code response was not an object.", None, false))
}

/// Step 3: poll until sign-in completes; 403/404 mean still pending.
pub async fn poll_authorization_code(
    issuer: &str,
    device_auth_id: &str,
    user_code: &str,
    poll_interval: u64,
) -> Result<Map<String, Value>, AuthError> {
    let url = format!(
        "{}/api/accounts/deviceauth/token",
        issuer.trim_end_matches('/')
    );
    let client = client_with(15.0)?;
    let start = StdInstant::now();
    let mut consecutive_blips = 0usize;
    let body = json!({"device_auth_id": device_auth_id, "user_code": user_code});
    while start.elapsed() < Duration::from_secs(DEVICE_POLL_MAX_SECONDS) {
        if poll_interval > 0 {
            tokio::time::sleep(Duration::from_secs(poll_interval)).await;
        }
        let response = match client.post(&url).json(&body).send().await {
            Ok(response) => response,
            Err(err) => {
                let text = err.without_url().to_string();
                consecutive_blips += 1;
                if consecutive_blips >= DEVICE_MAX_CONSECUTIVE_BLIPS {
                    return Err(error(
                        format!(
                            "Device auth polling request failed after {consecutive_blips} consecutive transport errors: {text}{}",
                            ssl_interop_hint(&text)
                        ),
                        Some("device_code_poll_error"),
                        false,
                    ));
                }
                continue;
            }
        };
        consecutive_blips = 0;
        let status = response.status().as_u16();
        let bytes = read_body_capped(response, &host_of(&url)).await?;
        if status == 200 {
            let data: Value = serde_json::from_slice(&bytes)
                .map_err(|_| error("Device auth response returned invalid JSON.", None, false))?;
            return data
                .as_object()
                .cloned()
                .ok_or_else(|| error("Device auth response was not an object.", None, false));
        }
        if status != 403 && status != 404 {
            return Err(error(
                format!("Device auth polling returned status {status}."),
                Some("device_code_poll_error"),
                false,
            ));
        }
    }
    Err(error(
        "Login timed out after 15 minutes.",
        Some("device_code_timeout"),
        false,
    ))
}

/// Step 4: swap the authorization code for tokens.
pub async fn exchange_authorization_code(
    issuer: &str,
    token_url: &str,
    client_id: &str,
    code_resp: &Map<String, Value>,
) -> Result<Map<String, Value>, AuthError> {
    let authorization_code = code_resp
        .get("authorization_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    let code_verifier = code_resp
        .get("code_verifier")
        .and_then(Value::as_str)
        .unwrap_or("");
    if authorization_code.is_empty() || code_verifier.is_empty() {
        return Err(error(
            "Device auth response missing authorization_code or code_verifier.",
            Some("device_code_incomplete_exchange"),
            false,
        ));
    }
    let redirect_uri = format!("{}/deviceauth/callback", issuer.trim_end_matches('/'));
    let form = [
        ("grant_type", "authorization_code"),
        ("code", authorization_code),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client_id),
        ("code_verifier", code_verifier),
    ];
    let (status, headers, bytes) = login_post(
        token_url,
        Some(&form),
        None,
        ("Token exchange failed", "token_exchange_failed"),
    )
    .await?;
    if status == 429 {
        return Err(rate_limited_error(
            retry_after(&headers),
            " during token exchange",
        ));
    }
    if status != 200 {
        return Err(error(
            format!("Token exchange returned status {status}."),
            Some("token_exchange_error"),
            false,
        ));
    }
    let tokens: Map<String, Value> = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| error("Token exchange returned invalid JSON.", None, false))?;
    if tokens
        .get("access_token")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(error(
            "Token exchange did not return an access_token.",
            Some("token_exchange_no_access_token"),
            false,
        ));
    }
    Ok(tokens)
}

/// Parsed Codex login result (same shape as `_codex_device_code_login`).
#[derive(Clone, Debug)]
pub struct CodexLogin {
    pub access_token: String,
    pub refresh_token: String,
    pub base_url: String,
    pub last_refresh: String,
    pub source: &'static str,
}

impl CodexLogin {
    fn from_tokens(tokens: &Map<String, Value>, base_url: String, source: &'static str) -> Self {
        Self {
            access_token: tokens
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            refresh_token: tokens
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            base_url,
            last_refresh: chrono::Utc::now().to_rfc3339(),
            source,
        }
    }
}

/// The OAuth issuer (loopback tests override with `HERMES_CODEX_ISSUER`).
pub fn issuer_url() -> String {
    std::env::var("HERMES_CODEX_ISSUER")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ISSUER.to_owned())
}

/// The OAuth token endpoint (loopback tests override with `HERMES_CODEX_TOKEN_URL`).
pub fn token_url() -> String {
    std::env::var("HERMES_CODEX_TOKEN_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| TOKEN_URL.to_owned())
}

/// The browser authorize URL (loopback tests override with `HERMES_CODEX_AUTHORIZE_URL`).
pub fn authorize_url_base() -> String {
    std::env::var("HERMES_CODEX_AUTHORIZE_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| AUTHORIZE_URL.to_owned())
}

/// The default Codex base URL, honouring `HERMES_CODEX_BASE_URL`.
pub fn base_url() -> String {
    std::env::var("HERMES_CODEX_BASE_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

/// Run the Codex device-code login against the default OpenAI issuer.
pub async fn device_code_login(out: &mut dyn Write) -> Result<CodexLogin, AuthError> {
    let issuer = issuer_url();
    let token = token_url();
    device_code_login_with(&issuer, &token, out).await
}

/// [`device_code_login`] with configurable issuer and token endpoints (loopback tests).
pub async fn device_code_login_with(
    issuer: &str,
    token_url: &str,
    out: &mut dyn Write,
) -> Result<CodexLogin, AuthError> {
    let issuer = issuer.trim_end_matches('/');
    let device_data = request_device_code(issuer, CLIENT_ID).await?;
    let user_code = device_data["user_code"].as_str().unwrap_or("");
    let device_auth_id = device_data["device_auth_id"].as_str().unwrap_or("");
    let interval = device_data["interval"].as_u64().unwrap_or(5);
    let _ = writeln!(out, "Signing in to OpenAI Codex...");
    let _ = writeln!(
        out,
        "(Hermes creates its own session — won't affect Codex CLI or VS Code)"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "To continue, follow these steps:\n");
    let _ = writeln!(out, "  1. Open this URL in your browser:");
    let _ = writeln!(out, "     {issuer}/codex/device\n");
    let _ = writeln!(out, "  2. Enter this code:");
    let _ = writeln!(out, "     {user_code}\n");
    let _ = writeln!(out, "Waiting for sign-in... (press Ctrl+C to cancel)");
    let _ = out.flush();
    let code_resp = poll_authorization_code(issuer, device_auth_id, user_code, interval).await?;
    let tokens = exchange_authorization_code(issuer, token_url, CLIENT_ID, &code_resp).await?;
    Ok(CodexLogin::from_tokens(
        &tokens,
        base_url(),
        DEVICE_CODE_SOURCE,
    ))
}

/// `_codex_refresh_failure_error`: decode a non-200 token refresh response.
fn refresh_failure_error(status: u16, bytes: &[u8]) -> AuthError {
    let mut code = "codex_refresh_failed".to_owned();
    let mut message = format!("Codex token refresh failed with status {status}.");
    if let Ok(Value::Object(err)) = serde_json::from_slice::<Value>(bytes) {
        match err.get("error") {
            Some(Value::Object(err_obj)) => {
                let nested_code = err_obj
                    .get("code")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| err_obj.get("type").and_then(Value::as_str));
                if let Some(nested_code) = nested_code.filter(|text| !text.is_empty()) {
                    code = nested_code.trim().to_owned();
                }
                if let Some(nested_msg) = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    message = format!("Codex token refresh failed: {}", nested_msg.trim());
                }
            }
            Some(Value::String(err_code)) if !err_code.is_empty() => {
                code = err_code.trim().to_owned();
                let description = err
                    .get("error_description")
                    .and_then(Value::as_str)
                    .or_else(|| err.get("message").and_then(Value::as_str))
                    .filter(|text| !text.is_empty());
                if let Some(description) = description {
                    message = format!("Codex token refresh failed: {}", description.trim());
                }
            }
            _ => {}
        }
    }
    if code == "refresh_token_reused" {
        message = "Codex refresh token was already consumed by another client \
            (e.g. Codex CLI or VS Code extension). Run `codex` in your terminal to generate \
            fresh tokens, then run `hermes auth add openai-codex` to re-authenticate."
            .to_owned();
    }
    let terminal = matches!(
        code.as_str(),
        "invalid_grant" | "invalid_token" | "invalid_request" | "refresh_token_reused"
    ) || matches!(status, 401 | 403);
    error(message, Some(&code), terminal)
}

/// `refresh_codex_oauth_pure`: POST the refresh grant; never mutates stored state.
pub async fn refresh_pure(
    refresh_token: &str,
    timeout_seconds: f64,
) -> Result<CodexLogin, AuthError> {
    let url = token_url();
    refresh_with_url(&url, refresh_token, timeout_seconds).await
}

/// [`refresh_pure`] against an explicit token endpoint (loopback tests).
pub async fn refresh_with_url(
    token_url: &str,
    refresh_token: &str,
    timeout_seconds: f64,
) -> Result<CodexLogin, AuthError> {
    let refresh = refresh_token.trim();
    if refresh.is_empty() {
        return Err(error(
            "Codex auth is missing refresh_token. Run `hermes auth add openai-codex` to re-authenticate.",
            Some("codex_auth_missing_refresh_token"),
            true,
        ));
    }
    let client = client_with(timeout_seconds.max(5.0))?;
    let response = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await
        .map_err(|e| transport_error(&e))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = read_body_capped(response, &host_of(token_url)).await?;
    if status == 429 {
        return Err(quota_exhausted_error(retry_after(&headers)));
    }
    if status != 200 {
        return Err(refresh_failure_error(status, &bytes));
    }
    let payload: Map<String, Value> = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| {
            error(
                "Codex token refresh returned invalid JSON.",
                Some("codex_refresh_invalid_json"),
                false,
            )
        })?;
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if access.is_empty() {
        return Err(error(
            "Codex token refresh response was missing access_token.",
            Some("codex_refresh_missing_access_token"),
            false,
        ));
    }
    let next_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .unwrap_or(refresh);
    let mut tokens = Map::new();
    tokens.insert("access_token".to_owned(), Value::String(access.to_owned()));
    tokens.insert(
        "refresh_token".to_owned(),
        Value::String(next_refresh.to_owned()),
    );
    Ok(CodexLogin::from_tokens(
        &tokens,
        base_url(),
        DEVICE_CODE_SOURCE,
    ))
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
        }
    }
    Some(output)
}

/// `_codex_access_token_is_expiring`'s `exp` lookup.
pub fn jwt_exp(token: &str) -> Option<f64> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64url_decode(payload)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.get("exp")?.as_f64()
}

pub fn is_expiring(token: &str, skew_seconds: f64) -> bool {
    jwt_exp(token)
        .is_some_and(|exp| exp <= chrono::Utc::now().timestamp() as f64 + skew_seconds.max(0.0))
}

/// Whether a pool credential belongs to the Codex OAuth login.
pub fn is_codex_credential(credential: &Credential) -> bool {
    if credential.auth_type != AUTH_TYPE_OAUTH
        || credential
            .refresh_token
            .as_deref()
            .is_none_or(|token| token.trim().is_empty())
    {
        return false;
    }
    if credential.extra.get("provider").and_then(Value::as_str) == Some("openai-codex")
        || credential.extra.get("auth_mode").and_then(Value::as_str) == Some("chatgpt")
    {
        return true;
    }
    if matches!(
        credential.source.as_str(),
        DEVICE_CODE_SOURCE | LOOPBACK_PKCE_SOURCE | "loopback_pkce" | "device-code"
    ) && credential
        .base_url
        .as_deref()
        .is_some_and(|url| url.contains("chatgpt.com") || url.contains("openai.com"))
    {
        return true;
    }
    false
}

/// Build the pool entry a Codex login mints.
pub fn pool_credential(login: &CodexLogin, label: String) -> Credential {
    let mut credential = Credential::api_key(
        label,
        login.access_token.clone(),
        Some(login.base_url.clone()),
    );
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = login.source.to_owned();
    credential.refresh_token = Some(login.refresh_token.clone());
    credential.last_refresh = Some(login.last_refresh.clone());
    credential.expires_at = jwt_exp(&login.access_token)
        .and_then(|exp| chrono::DateTime::from_timestamp(exp as i64, 0))
        .map(|at| at.to_rfc3339());
    credential.extra.insert(
        "provider".to_owned(),
        Value::String("openai-codex".to_owned()),
    );
    credential
        .extra
        .insert("auth_mode".to_owned(), Value::String("chatgpt".to_owned()));
    credential.last_status = None;
    credential.last_status_at = None;
    credential.last_error_code = None;
    credential.last_error_reason = None;
    credential.last_error_message = None;
    credential.last_error_reset_at = None;
    credential
}

/// Refresh a pool credential with the Codex grant.
pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    let refreshed = refresh_pure(
        credential.refresh_token.as_deref().unwrap_or_default(),
        20.0,
    )
    .await?;
    let mut updated = credential.clone();
    updated.access_token.clone_from(&refreshed.access_token);
    updated.refresh_token = Some(refreshed.refresh_token.clone());
    updated.last_refresh = Some(refreshed.last_refresh.clone());
    updated.expires_at = jwt_exp(&refreshed.access_token)
        .and_then(|exp| chrono::DateTime::from_timestamp(exp as i64, 0))
        .map(|at| at.to_rfc3339());
    updated.last_status = None;
    updated.last_status_at = None;
    updated.last_error_code = None;
    updated.last_error_reason = None;
    updated.last_error_message = None;
    updated.last_error_reset_at = None;
    Ok(updated)
}

/// `auth.adopt_external_logins` (default true) for the active profile.
pub fn adopt_external_logins() -> bool {
    let Some(root) = hermes_config::credentials::active_root() else {
        return true;
    };
    hermes_config::profile_config::read_config(&root)
        .ok()
        .and_then(|text| hermes_config::document::parse_document(&text).ok())
        .and_then(|config| config["auth"]["adopt_external_logins"].as_bool())
        .unwrap_or(true)
}

/// The Codex CLI auth file: `HERMES_CODEX_CLI_AUTH_PATH`, `$CODEX_HOME/auth.json`, else
/// `~/.codex/auth.json`.
pub fn cli_auth_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_CODEX_CLI_AUTH_PATH")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return Some(path);
    }
    if let Some(home) = std::env::var("CODEX_HOME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(home).join("auth.json"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".codex").join("auth.json"))
}

/// Read `tokens.{access_token,refresh_token}` from a Codex CLI `auth.json` when the access token
/// is not already expired (`_import_codex_cli_tokens`; never writes).
pub fn import_cli_tokens_from(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let document: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let tokens = document.get("tokens")?.as_object()?.clone();
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)?;
    let refresh = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)?;
    if is_expiring(&access, 0.0) {
        return None;
    }
    let mut normalized = tokens;
    normalized.insert("access_token".into(), Value::String(access));
    normalized.insert("refresh_token".into(), Value::String(refresh));
    Some(normalized)
}

/// Read the configured Codex CLI login, if valid.
pub fn import_cli_tokens() -> Option<Map<String, Value>> {
    import_cli_tokens_from(&cli_auth_path()?)
}

/// A fresh pool login from the Codex CLI login file (`hermes auth add openai-codex --from-cli`).
pub fn cli_import_login() -> Option<(PathBuf, CodexLogin)> {
    let path = cli_auth_path()?;
    let tokens = import_cli_tokens_from(&path)?;
    let login = CodexLogin::from_tokens(&tokens, base_url(), CLI_IMPORT_SOURCE);
    Some((path, login))
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64url_decode(payload)?;
    serde_json::from_slice(&decoded).ok()
}

/// `_codex_principal_identity`: `(chatgpt_account_id, chatgpt_user_id|sub)` from the access JWT.
pub fn principal_identity(token: &str) -> Option<(String, String)> {
    let claims = jwt_claims(token)?;
    let auth = claims.get("https://api.openai.com/auth")?;
    let account = auth
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    let subject = auth
        .get("chatgpt_user_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            claims
                .get("sub")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })?;
    Some((account.to_owned(), subject.to_owned()))
}

fn cli_recovery_allowed(observed_access: &str, imported_access: &str) -> bool {
    let Some(known) = principal_identity(observed_access) else {
        return true;
    };
    principal_identity(imported_access).is_none_or(|imported| imported == known)
}

/// Adopt a valid Codex CLI token pair after a terminal refresh refusal, preserving the refresh
/// token chain when the CLI login belongs to the same ChatGPT workspace.
pub fn recover_from_cli(credential: &Credential) -> Option<Credential> {
    if !adopt_external_logins() {
        return None;
    }
    let tokens = import_cli_tokens()?;
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    if !cli_recovery_allowed(&credential.access_token, access) {
        return None;
    }
    let login = CodexLogin::from_tokens(&tokens, base_url(), DEVICE_CODE_SOURCE);
    let mut updated = pool_credential(&login, credential.label.clone());
    updated.id.clone_from(&credential.id);
    updated.priority = credential.priority;
    updated.request_count = credential.request_count;
    updated.source.clone_from(&credential.source);
    updated.base_url = credential.base_url.clone().or(updated.base_url.clone());
    Some(updated)
}

/// Persisted `providers.openai-codex` block (`_save_codex_tokens` shape).
pub fn provider_state_from_login(login: &CodexLogin, label: Option<&str>) -> Value {
    let mut state = Map::new();
    state.insert(
        "tokens".to_owned(),
        json!({
            "access_token": login.access_token,
            "refresh_token": login.refresh_token,
        }),
    );
    state.insert(
        "last_refresh".to_owned(),
        Value::String(login.last_refresh.clone()),
    );
    state.insert("auth_mode".to_owned(), Value::String("chatgpt".to_owned()));
    if let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) {
        state.insert("label".to_owned(), Value::String(label.to_owned()));
    }
    Value::Object(state)
}

/// Persist a Codex login into `providers.openai-codex`.
pub fn save_provider_state(
    root: &Path,
    login: &CodexLogin,
    label: Option<&str>,
    active: ActiveMode,
) -> std::io::Result<()> {
    store::save_provider_state(
        root,
        "openai-codex",
        &provider_state_from_login(login, label),
        active,
    )
}

/// Reconstruct a pool credential from a stored `providers.openai-codex` singleton.
pub fn credential_from_state(state: &Value) -> Option<Credential> {
    let tokens = state.get("tokens")?;
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    let refresh = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    let login = CodexLogin {
        access_token: access.to_owned(),
        refresh_token: refresh.to_owned(),
        base_url: state
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(base_url),
        last_refresh: state
            .get("last_refresh")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        source: "device_code",
    };
    let label = state
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("openai-codex")
        .to_owned();
    let mut credential = pool_credential(&login, label);
    credential.expires_at = jwt_exp(access)
        .and_then(|exp| chrono::DateTime::from_timestamp(exp as i64, 0))
        .map(|at| at.to_rfc3339());
    Some(credential)
}

/// Update `providers.openai-codex` after a refresh only when it still holds the previous pair
/// (or the previous credential is the device-code singleton).
pub fn update_provider_state(
    root: &Path,
    previous: &Credential,
    updated: &Credential,
) -> std::io::Result<bool> {
    let Some(existing) = store::load_provider_state(root, "openai-codex") else {
        return Ok(false);
    };
    let existing_access = existing
        .get("tokens")
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !existing_access.is_empty() && existing_access != previous.access_token.trim() {
        return Ok(false);
    }
    let mut state = existing.as_object().cloned().unwrap_or_default();
    let refresh = updated
        .refresh_token
        .clone()
        .unwrap_or_else(|| previous.refresh_token.clone().unwrap_or_default());
    state.insert(
        "tokens".to_owned(),
        json!({"access_token": updated.access_token, "refresh_token": refresh}),
    );
    if let Some(last_refresh) = updated.last_refresh.clone() {
        state.insert("last_refresh".to_owned(), Value::String(last_refresh));
    }
    state.insert("auth_mode".to_owned(), Value::String("chatgpt".to_owned()));
    if !updated.label.trim().is_empty() && !state.contains_key("label") {
        state.insert("label".to_owned(), Value::String(updated.label.clone()));
    }
    store::save_provider_state(
        root,
        "openai-codex",
        &Value::Object(state),
        ActiveMode::Keep,
    )?;
    Ok(true)
}

/// Upstream leaves the Codex singleton for the next explicit login rather than deleting it on a
/// pool refresh failure; this hook keeps that behaviour explicit.
pub fn quarantine_provider_state(_root: &Path, _previous: &Credential) -> std::io::Result<()> {
    Ok(())
}

fn random_state() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("operating system randomness");
    bytes
        .iter()
        .map(|byte| ALPHABET[(byte & 63) as usize] as char)
        .collect()
}

/// `_codex_browser_authorize_url`.
pub fn authorize_url(redirect_uri: &str, state: &str, code_challenge: &str) -> String {
    let mut url = reqwest::Url::parse(AUTHORIZE_URL).expect("static URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", BROWSER_SCOPE)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("state", state);
    url.into()
}

async fn exchange_code(
    token_url: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<CodexLogin, AuthError> {
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", CLIENT_ID),
        ("code_verifier", code_verifier),
    ];
    let (status, headers, bytes) = login_post(
        token_url,
        Some(&form),
        None,
        ("Token exchange failed", "token_exchange_failed"),
    )
    .await?;
    if status == 429 {
        return Err(rate_limited_error(
            retry_after(&headers),
            " during token exchange",
        ));
    }
    if status != 200 {
        return Err(error(
            format!("Token exchange returned status {status}."),
            Some("token_exchange_error"),
            false,
        ));
    }
    let tokens: Map<String, Value> = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| error("Token exchange returned invalid JSON.", None, false))?;
    if tokens
        .get("access_token")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(error(
            "Token exchange did not return an access_token.",
            Some("token_exchange_no_access_token"),
            false,
        ));
    }
    Ok(CodexLogin::from_tokens(
        &tokens,
        base_url(),
        LOOPBACK_PKCE_SOURCE,
    ))
}

/// `_codex_browser_login`: authorization-code + PKCE on the loopback listener.
/// `port == 0` binds an ephemeral port (tests); the default is the registered 1455.
pub async fn browser_login_with(
    port: u16,
    authorize: &str,
    token_url: &str,
    out: &mut dyn Write,
    open_browser: bool,
    timeout_seconds: Option<f64>,
) -> Result<CodexLogin, AuthError> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|_| {
            error(
                format!(
                    "Port {port} is already in use (a Codex CLI sign-in may be running). \
                     OpenAI only redirects to that port, so falling back to the device-code login."
                ),
                Some(PORT_BUSY_CODE),
                false,
            )
        })?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| error(e.to_string(), None, false))?
        .port();
    let (verifier, challenge) = super::anthropic::generate_pkce();
    let state = random_state();
    let redirect_uri = format!("http://localhost:{actual_port}{BROWSER_CALLBACK_PATH}");
    let mut url = reqwest::Url::parse(authorize).expect("authorize URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", BROWSER_SCOPE)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("state", &state);
    let auth_url = url.to_string();
    let _ = writeln!(out);
    let _ = writeln!(out, "Signing in to OpenAI Codex (browser authorization)...");
    let _ = writeln!(
        out,
        "(Hermes creates its own session — won't affect Codex CLI or VS Code)"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Open this URL to authorize Hermes:\n  {auth_url}\n");
    if open_browser && super::open_browser(&auth_url) {
        let _ = writeln!(out, "Browser opened for OpenAI authorization.");
    }
    let wait = timeout_seconds
        .filter(|seconds| *seconds > 0.0)
        .unwrap_or(BROWSER_CALLBACK_TIMEOUT_SECONDS);
    let _ = writeln!(
        out,
        "Waiting for the OpenAI callback on {redirect_uri} (timeout {}s, Ctrl+C to cancel)...",
        wait as u64
    );
    let _ = out.flush();
    let deadline = Instant::now() + Duration::from_secs_f64(wait);
    let callback = loop {
        let accepted = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| {
                error(
                    "Timed out waiting for the OpenAI authorization callback.",
                    Some("codex_browser_callback_timeout"),
                    false,
                )
            })?
            .map_err(|e| error(e.to_string(), None, false))?;
        let (mut socket, _) = accepted;
        let mut buffer = vec![0u8; 8192];
        let size = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buffer))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..size]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let parsed = reqwest::Url::parse(&format!("http://localhost{target}")).ok();
        let path = parsed.as_ref().map(reqwest::Url::path).unwrap_or("");
        let reply = if path == BROWSER_CALLBACK_PATH {
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 21\r\nConnection: close\r\n\r\nAuthorization received."
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        };
        let _ = socket.write_all(reply.as_bytes()).await;
        let _ = socket.shutdown().await;
        if path != BROWSER_CALLBACK_PATH {
            continue;
        }
        let mut error_code = None;
        let mut error_description = None;
        let mut code = None;
        let mut returned_state = None;
        if let Some(parsed) = parsed {
            for (key, value) in parsed.query_pairs() {
                match key.as_ref() {
                    "error" => error_code = Some(value.into_owned()),
                    "error_description" => error_description = Some(value.into_owned()),
                    "code" => code = Some(value.into_owned()),
                    "state" => returned_state = Some(value.into_owned()),
                    _ => {}
                }
            }
        }
        if let Some(err) = error_code {
            let detail = error_description.unwrap_or_else(|| err.clone());
            return Err(error(
                format!("OpenAI authorization failed: {detail}"),
                Some("codex_browser_auth_denied"),
                false,
            ));
        }
        if returned_state.as_deref() != Some(state.as_str()) {
            return Err(error(
                "Authorization callback state mismatch — the redirect did not come from this login. Aborting.",
                Some("codex_browser_state_mismatch"),
                false,
            ));
        }
        let code = code.unwrap_or_default().trim().to_owned();
        if code.is_empty() {
            return Err(error(
                "Authorization callback did not carry a code.",
                Some("codex_browser_no_code"),
                false,
            ));
        }
        break code;
    };
    let _ = writeln!(out, "Exchanging the authorization code for Codex tokens...");
    exchange_code(token_url, &callback, &redirect_uri, &verifier).await
}

/// Run the browser PKCE login against the default OpenAI endpoints.
pub async fn browser_login(
    out: &mut dyn Write,
    open_browser: bool,
    timeout_seconds: Option<f64>,
) -> Result<CodexLogin, AuthError> {
    let authorize = authorize_url_base();
    let token = token_url();
    browser_login_with(
        BROWSER_CALLBACK_PORT,
        &authorize,
        &token,
        out,
        open_browser,
        timeout_seconds,
    )
    .await
}

#[cfg(test)]
mod tests;
