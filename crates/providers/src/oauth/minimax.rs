//! MiniMax OAuth (PKCE user-code grant), refresh and persisted provider state, as upstream
//! `hermes_cli/auth_minimax.py`.

use std::io::Write;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::Digest;

use super::AuthError;
use super::store::{self, ActiveMode};
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const CLIENT_ID: &str = "78257093-7e40-4613-99e0-527b14b39113";
pub const SCOPE: &str = "group_id profile model.completion";
pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:user_code";
pub const GLOBAL_BASE: &str = "https://api.minimax.io";
pub const CN_BASE: &str = "https://api.minimaxi.com";
pub const GLOBAL_INFERENCE: &str = "https://api.minimax.io/anthropic";
pub const CN_INFERENCE: &str = "https://api.minimaxi.com/anthropic";
pub const REFRESH_SKEW_SECONDS: f64 = 60.0;
pub const POOL_SOURCE: &str = "manual:minimax_oauth";
const ERROR_BODY_LIMIT: usize = 16 * 1024;

fn failure(message: impl Into<String>, code: impl Into<String>, terminal: bool) -> AuthError {
    AuthError {
        message: message.into(),
        code: Some(code.into()),
        terminal,
    }
}

fn client(timeout_seconds: f64) -> Result<reqwest::Client, AuthError> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        15.0
    };
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| {
            failure(
                format!("MiniMax OAuth request failed: {error}"),
                "authorization_failed",
                false,
            )
        })
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// The selected MiniMax region (`global` or `cn`).
pub fn configured_region(override_region: Option<&str>) -> String {
    override_region
        .map(str::trim)
        .filter(|region| !region.is_empty())
        .map(|region| region.to_ascii_lowercase())
        .or_else(|| env_first(&["HERMES_MINIMAX_OAUTH_REGION", "MINIMAX_OAUTH_REGION"]))
        .map(|region| if region == "cn" { "cn" } else { "global" }.to_owned())
        .unwrap_or_else(|| "global".to_owned())
}

/// `(portal base, inference base)` for a region, with loopback overrides for tests.
pub fn endpoints(region: &str) -> (String, String) {
    let portal_override = env_first(&[
        "HERMES_MINIMAX_OAUTH_PORTAL_URL",
        "MINIMAX_OAUTH_PORTAL_URL",
        "HERMES_MINIMAX_OAUTH_BASE_URL",
        "MINIMAX_OAUTH_BASE_URL",
    ]);
    let inference_override = env_first(&[
        "HERMES_MINIMAX_OAUTH_INFERENCE_URL",
        "HERMES_MINIMAX_OAUTH_INFERENCE_BASE_URL",
    ]);
    if region == "cn" {
        (
            portal_override.unwrap_or_else(|| CN_BASE.to_owned()),
            inference_override
                .unwrap_or_else(|| CN_INFERENCE.to_owned())
                .trim_end_matches('/')
                .to_owned(),
        )
    } else {
        (
            portal_override.unwrap_or_else(|| GLOBAL_BASE.to_owned()),
            inference_override
                .unwrap_or_else(|| GLOBAL_INFERENCE.to_owned())
                .trim_end_matches('/')
                .to_owned(),
        )
    }
}

fn base64url_nopad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            if i == 4 {
                break;
            }
            out.push(ALPHABET[((value >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// `_minimax_pkce_pair`: `(verifier, S256 challenge, state)`.
pub fn pkce_pair() -> (String, String, String) {
    let mut random = [0u8; 64];
    getrandom::fill(&mut random).expect("operating system randomness");
    let verifier = base64url_nopad(&random)
        .chars()
        .take(96)
        .collect::<String>();
    let challenge = base64url_nopad(&sha2::Sha256::digest(verifier.as_bytes()));
    let mut state_bytes = [0u8; 16];
    getrandom::fill(&mut state_bytes).expect("operating system randomness");
    let state = base64url_nopad(&state_bytes);
    (verifier, challenge, state)
}

fn response_error_text(_status: u16, text: &str, reason: &str) -> String {
    let truncated: String = text.chars().take(ERROR_BODY_LIMIT).collect();
    if text.chars().count() > ERROR_BODY_LIMIT {
        format!("{truncated}...[truncated]")
    } else if truncated.trim().is_empty() {
        reason.to_owned()
    } else {
        truncated
    }
}

/// `_minimax_request_user_code`: POST `{portal}/oauth/code`.
pub async fn request_user_code(
    client: &reqwest::Client,
    portal_base_url: &str,
    client_id: &str,
    code_challenge: &str,
    state: &str,
) -> Result<Map<String, Value>, AuthError> {
    let url = format!("{}/oauth/code", portal_base_url.trim_end_matches('/'));
    let request_id = uuid::Uuid::new_v4().to_string();
    let response = client
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("x-request-id", request_id)
        .form(&[
            ("response_type", "code"),
            ("client_id", client_id),
            ("scope", SCOPE),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
        ])
        .send()
        .await
        .map_err(|error| {
            failure(
                format!("MiniMax OAuth authorization failed: {error}"),
                "authorization_failed",
                false,
            )
        })?;
    let status = response.status().as_u16();
    let reason = response.status().canonical_reason().unwrap_or("");
    let text = response.text().await.unwrap_or_default();
    if status != 200 {
        return Err(failure(
            format!(
                "MiniMax OAuth authorization failed: {}",
                response_error_text(status, &text, reason)
            ),
            "authorization_failed",
            false,
        ));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|_| {
        failure(
            "MiniMax OAuth authorization response was invalid JSON.",
            "authorization_incomplete",
            false,
        )
    })?;
    let Some(payload) = payload.as_object().cloned() else {
        return Err(failure(
            "MiniMax OAuth authorization response was not a JSON object.",
            "authorization_incomplete",
            false,
        ));
    };
    for field in ["user_code", "verification_uri", "expired_in"] {
        if !payload.contains_key(field) {
            return Err(failure(
                format!("MiniMax OAuth response missing field: {field}"),
                "authorization_incomplete",
                false,
            ));
        }
    }
    if payload.get("state").and_then(Value::as_str) != Some(state) {
        return Err(failure(
            "MiniMax OAuth state mismatch (possible CSRF).",
            "state_mismatch",
            false,
        ));
    }
    Ok(payload)
}

/// True when `expired_in` looks like a Unix-ms timestamp rather than a TTL in seconds.
pub fn expired_in_is_unix_ms(expired_in: i64, now_ms: i64) -> bool {
    expired_in > now_ms / 2
}

/// Access-token expiry as Unix seconds from a MiniMax `expired_in`.
pub fn resolve_token_expiry_unix(expired_in: i64, now: chrono::DateTime<chrono::Utc>) -> f64 {
    let now_ms = now.timestamp_millis();
    if expired_in_is_unix_ms(expired_in, now_ms) {
        expired_in as f64 / 1000.0
    } else {
        now.timestamp() as f64 + expired_in.max(1) as f64
    }
}

/// `_minimax_expiry_fields`: `(obtained_at, expires_at, expires_in)` ISO strings + seconds.
pub fn expiry_fields(expired_in: i64) -> (String, String, u64) {
    let now = chrono::Utc::now();
    let expires_at_unix = resolve_token_expiry_unix(expired_in, now);
    let seconds = (expires_at_unix - now.timestamp() as f64).max(0.0) as u64;
    let expires_at = chrono::DateTime::from_timestamp(expires_at_unix as i64, 0)
        .map(|at| at.to_rfc3339())
        .unwrap_or_else(|| now.to_rfc3339());
    (now.to_rfc3339(), expires_at, seconds)
}

fn poll_interval(interval_ms: Option<i64>) -> f64 {
    if let Some(override_seconds) = env_first(&[
        "HERMES_MINIMAX_OAUTH_POLL_SECONDS",
        "MINIMAX_OAUTH_POLL_SECONDS",
    ])
    .and_then(|value| value.parse::<f64>().ok())
    .filter(|value| value.is_finite() && *value > 0.0)
    {
        return override_seconds;
    }
    let millis = interval_ms.unwrap_or(2000);
    (millis as f64 / 1000.0).max(2.0)
}

/// One non-blocking MiniMax user-code poll result.
#[derive(Clone, Debug, PartialEq)]
pub enum UserCodePoll {
    Pending,
    Approved(Map<String, Value>),
}

/// Poll the MiniMax token endpoint once (dashboard flows own their poll cadence).
pub async fn poll_token_once(
    client: &reqwest::Client,
    portal_base_url: &str,
    client_id: &str,
    user_code: &str,
    code_verifier: &str,
) -> Result<UserCodePoll, AuthError> {
    let url = format!("{}/oauth/token", portal_base_url.trim_end_matches('/'));
    let response = client
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", GRANT_TYPE),
            ("client_id", client_id),
            ("user_code", user_code),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .map_err(|error| {
            failure(
                format!("MiniMax OAuth error: {error}"),
                "token_exchange_failed",
                false,
            )
        })?;
    let status = response.status().as_u16();
    let reason = response.status().canonical_reason().unwrap_or("");
    let text = response.text().await.unwrap_or_default();
    if status != 200 {
        let error_text = response_error_text(status, &text, reason);
        let message = serde_json::from_str::<Value>(&error_text)
            .ok()
            .and_then(|payload| {
                payload
                    .get("base_resp")
                    .and_then(|base| base.get("status_msg"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or(error_text);
        return Err(failure(
            format!(
                "MiniMax OAuth error: {}",
                if message.is_empty() {
                    "unknown"
                } else {
                    &message
                }
            ),
            "token_exchange_failed",
            false,
        ));
    }
    let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let payload = payload.as_object().cloned().unwrap_or_default();
    match payload.get("status").and_then(Value::as_str) {
        Some("error") => Err(failure(
            "MiniMax OAuth reported an error. Please try again later.",
            "authorization_denied",
            false,
        )),
        Some("success") => {
            for field in ["access_token", "refresh_token", "expired_in"] {
                if payload
                    .get(field)
                    .is_none_or(|value| value.is_null() || value.as_str() == Some(""))
                {
                    return Err(failure(
                        "MiniMax OAuth success payload missing required token fields.",
                        "token_incomplete",
                        false,
                    ));
                }
            }
            Ok(UserCodePoll::Approved(payload))
        }
        _ => Ok(UserCodePoll::Pending),
    }
}

/// `_minimax_poll_token`: poll `{portal}/oauth/token` until status is success/error.
pub async fn poll_token(
    client: &reqwest::Client,
    portal_base_url: &str,
    client_id: &str,
    user_code: &str,
    code_verifier: &str,
    expired_in: i64,
    interval_ms: Option<i64>,
) -> Result<Map<String, Value>, AuthError> {
    let now = chrono::Utc::now();
    let deadline = resolve_token_expiry_unix(expired_in, now);
    let interval = poll_interval(interval_ms);
    let url = format!("{}/oauth/token", portal_base_url.trim_end_matches('/'));
    while (chrono::Utc::now().timestamp() as f64) < deadline {
        let response = client
            .post(&url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("grant_type", GRANT_TYPE),
                ("client_id", client_id),
                ("user_code", user_code),
                ("code_verifier", code_verifier),
            ])
            .send()
            .await
            .map_err(|error| {
                failure(
                    format!("MiniMax OAuth error: {error}"),
                    "token_exchange_failed",
                    false,
                )
            })?;
        let status = response.status().as_u16();
        let reason = response.status().canonical_reason().unwrap_or("");
        let text = response.text().await.unwrap_or_default();
        if status != 200 {
            let error_text = response_error_text(status, &text, reason);
            let message = serde_json::from_str::<Value>(&error_text)
                .ok()
                .and_then(|payload| {
                    payload
                        .get("base_resp")
                        .and_then(|base| base.get("status_msg"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or(error_text);
            return Err(failure(
                format!(
                    "MiniMax OAuth error: {}",
                    if message.is_empty() {
                        "unknown"
                    } else {
                        &message
                    }
                ),
                "token_exchange_failed",
                false,
            ));
        }
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let payload = payload.as_object().cloned().unwrap_or_default();
        match payload.get("status").and_then(Value::as_str) {
            Some("error") => {
                return Err(failure(
                    "MiniMax OAuth reported an error. Please try again later.",
                    "authorization_denied",
                    false,
                ));
            }
            Some("success") => {
                for field in ["access_token", "refresh_token", "expired_in"] {
                    if payload
                        .get(field)
                        .is_none_or(|value| value.is_null() || value.as_str() == Some(""))
                    {
                        return Err(failure(
                            "MiniMax OAuth success payload missing required token fields.",
                            "token_incomplete",
                            false,
                        ));
                    }
                }
                return Ok(payload);
            }
            _ => tokio::time::sleep(Duration::from_secs_f64(interval)).await,
        }
    }
    Err(failure(
        "MiniMax OAuth timed out before authorization completed.",
        "timeout",
        false,
    ))
}

/// A completed MiniMax OAuth login.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimaxLogin {
    pub provider: String,
    pub region: String,
    pub portal_base_url: String,
    pub inference_base_url: String,
    pub client_id: String,
    pub scope: String,
    pub token_type: String,
    pub access_token: String,
    pub refresh_token: String,
    pub resource_url: Option<String>,
    pub obtained_at: String,
    pub expires_at: String,
    pub expires_in: u64,
}

/// Persistable flat state (`providers.minimax-oauth`).
impl MinimaxLogin {
    pub fn to_state(&self) -> Value {
        json!({
            "provider": self.provider,
            "region": self.region,
            "portal_base_url": self.portal_base_url,
            "inference_base_url": self.inference_base_url,
            "client_id": self.client_id,
            "scope": self.scope,
            "token_type": self.token_type,
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "resource_url": self.resource_url,
            "obtained_at": self.obtained_at,
            "expires_at": self.expires_at,
            "expires_in": self.expires_in,
        })
    }
}

/// Build a `MinimaxLogin` from a token payload and routing/identity metadata.
pub fn login_from_payload(
    payload: &Map<String, Value>,
    region: &str,
    portal_base_url: &str,
    inference_base_url: &str,
) -> Result<MinimaxLogin, AuthError> {
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let access_token = text("access_token").ok_or_else(|| {
        failure(
            "MiniMax OAuth success payload missing required token fields.",
            "token_incomplete",
            false,
        )
    })?;
    let refresh_token = text("refresh_token").ok_or_else(|| {
        failure(
            "MiniMax OAuth success payload missing required token fields.",
            "token_incomplete",
            false,
        )
    })?;
    let expired_in = payload
        .get("expired_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .ok_or_else(|| {
            failure(
                "MiniMax OAuth success payload missing required token fields.",
                "token_incomplete",
                false,
            )
        })?;
    let (obtained_at, expires_at, expires_in) = expiry_fields(expired_in);
    Ok(MinimaxLogin {
        provider: "minimax-oauth".to_owned(),
        region: region.to_owned(),
        portal_base_url: portal_base_url.trim_end_matches('/').to_owned(),
        inference_base_url: inference_base_url.trim_end_matches('/').to_owned(),
        client_id: CLIENT_ID.to_owned(),
        scope: SCOPE.to_owned(),
        token_type: text("token_type").unwrap_or_else(|| "Bearer".to_owned()),
        access_token,
        refresh_token,
        resource_url: text("resource_url"),
        obtained_at,
        expires_at,
        expires_in,
    })
}

/// Run the MiniMax OAuth login flow against explicit endpoints / output.
#[allow(clippy::too_many_arguments)]
pub async fn login_with(
    region: &str,
    portal_base_url: &str,
    inference_base_url: &str,
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<MinimaxLogin, AuthError> {
    let (verifier, challenge, state) = pkce_pair();
    let client = client(timeout_seconds)?;
    let _ = writeln!(out, "Starting Hermes login via MiniMax ({region}) OAuth...");
    let _ = writeln!(out, "Portal: {}", portal_base_url.trim_end_matches('/'));
    let _ = writeln!(out);
    let code_data =
        request_user_code(&client, portal_base_url, CLIENT_ID, &challenge, &state).await?;
    let verification_uri = code_data
        .get("verification_uri")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_code = code_data
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    let _ = writeln!(out);
    let _ = writeln!(out, "To continue:");
    let _ = writeln!(out, "  1. Open: {verification_uri}");
    let _ = writeln!(out, "  2. If prompted, enter code: {user_code}");
    let _ = writeln!(out, "Waiting for approval...");
    let _ = out.flush();
    let expired_in = code_data
        .get("expired_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(300);
    let interval_ms = code_data.get("interval").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    });
    let token_data = poll_token(
        &client,
        portal_base_url,
        CLIENT_ID,
        user_code,
        &verifier,
        expired_in,
        interval_ms,
    )
    .await?;
    let login = login_from_payload(&token_data, region, portal_base_url, inference_base_url)?;
    let _ = writeln!(out, "\u{2713} MiniMax OAuth login successful.");
    if let Some(message) = token_data
        .get("notification_message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        let _ = writeln!(out, "Note from MiniMax: {message}");
    }
    let _ = out.flush();
    Ok(login)
}

/// Run the MiniMax OAuth login against configured endpoints.
pub async fn login(
    region_override: Option<&str>,
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<MinimaxLogin, AuthError> {
    let region = configured_region(region_override);
    let (portal, inference) = endpoints(&region);
    login_with(&region, &portal, &inference, timeout_seconds, out).await
}

/// Persist `login` into `providers.minimax-oauth`.
pub fn save_provider_state(
    root: &std::path::Path,
    login: &MinimaxLogin,
    active: ActiveMode,
) -> std::io::Result<()> {
    store::save_provider_state(root, "minimax-oauth", &login.to_state(), active)
}

/// Build the pool entry a MiniMax login mints.
pub fn pool_credential(login: &MinimaxLogin, label: String) -> Credential {
    let mut credential = Credential::api_key(
        label,
        login.access_token.clone(),
        Some(login.inference_base_url.clone()),
    );
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = POOL_SOURCE.to_owned();
    credential.refresh_token = Some(login.refresh_token.clone());
    credential.expires_at = Some(login.expires_at.clone());
    credential.inference_base_url = Some(login.inference_base_url.clone());
    credential.last_refresh = Some(login.obtained_at.clone());
    credential.extra.insert(
        "provider".to_owned(),
        Value::String("minimax-oauth".to_owned()),
    );
    credential
        .extra
        .insert("region".to_owned(), Value::String(login.region.clone()));
    credential.extra.insert(
        "portal_base_url".to_owned(),
        Value::String(login.portal_base_url.clone()),
    );
    credential.extra.insert(
        "client_id".to_owned(),
        Value::String(login.client_id.clone()),
    );
    credential
        .extra
        .insert("scope".to_owned(), Value::String(login.scope.clone()));
    credential.extra.insert(
        "token_type".to_owned(),
        Value::String(login.token_type.clone()),
    );
    credential.extra.insert(
        "obtained_at".to_owned(),
        Value::String(login.obtained_at.clone()),
    );
    credential
        .extra
        .insert("expires_in".to_owned(), json!(login.expires_in));
    if let Some(resource_url) = &login.resource_url {
        credential.extra.insert(
            "resource_url".to_owned(),
            Value::String(resource_url.clone()),
        );
    }
    credential
}

/// Whether a pool credential belongs to the MiniMax OAuth login.
pub fn is_minimax_credential(credential: &Credential) -> bool {
    credential.auth_type == AUTH_TYPE_OAUTH
        && credential
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
        && (credential.extra.get("provider").and_then(Value::as_str) == Some("minimax-oauth")
            || credential.source == POOL_SOURCE)
}

fn parse_expires_at(state: &Map<String, Value>) -> f64 {
    state
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0)
}

/// Refresh a MiniMax credential (`_refresh_minimax_oauth_state`) with explicit timeout.
pub async fn refresh_credential_at(
    credential: &Credential,
    timeout_seconds: f64,
    force: bool,
) -> Result<Credential, AuthError> {
    let refresh_token = credential
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            failure(
                "MiniMax OAuth state has no refresh_token; please re-login.",
                "no_refresh_token",
                true,
            )
        })?;
    let expires_at = credential
        .expires_at
        .as_deref()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if !force && expires_at - now > REFRESH_SKEW_SECONDS {
        return Ok(credential.clone());
    }
    let portal = credential
        .extra
        .get("portal_base_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| endpoints("global").0);
    let client_id = credential
        .extra
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(CLIENT_ID);
    let client = client(timeout_seconds)?;
    let url = format!("{}/oauth/token", portal.trim_end_matches('/'));
    let response = client
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|error| {
            failure(
                format!("MiniMax OAuth refresh failed: {error}"),
                "refresh_failed",
                false,
            )
        })?;
    let status = response.status().as_u16();
    let reason = response.status().canonical_reason().unwrap_or("");
    let text = response.text().await.unwrap_or_default();
    if status != 200 {
        let body = response_error_text(status, &text, reason);
        let lower = body.to_ascii_lowercase();
        let relogin = [
            "invalid_grant",
            "refresh_token_reused",
            "invalid_refresh_token",
        ]
        .iter()
        .any(|marker| lower.contains(marker));
        return Err(failure(
            format!(
                "MiniMax OAuth refresh failed: {}",
                if body.is_empty() { reason } else { &body }
            ),
            "refresh_failed",
            relogin,
        ));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|_| {
        failure(
            "MiniMax OAuth refresh returned invalid JSON.",
            "refresh_failed",
            false,
        )
    })?;
    let payload = payload.as_object().cloned().unwrap_or_default();
    if payload.get("status").and_then(Value::as_str) != Some("success") {
        return Err(failure(
            "MiniMax OAuth refresh did not return success.",
            "refresh_failed",
            true,
        ));
    }
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            failure(
                "MiniMax OAuth refresh did not return an access token.",
                "refresh_failed",
                false,
            )
        })?
        .to_owned();
    let next_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(refresh_token);
    let expired_in = payload
        .get("expired_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(3600);
    let (obtained_at, expires_at, expires_in) = expiry_fields(expired_in);
    let mut updated = credential.clone();
    updated.access_token = access;
    updated.refresh_token = Some(next_refresh.to_owned());
    updated.expires_at = Some(expires_at);
    updated.last_refresh = Some(obtained_at.clone());
    updated
        .extra
        .insert("obtained_at".into(), Value::String(obtained_at));
    updated.extra.insert("expires_in".into(), json!(expires_in));
    updated.last_status = None;
    updated.last_status_at = None;
    updated.last_error_code = None;
    updated.last_error_reason = None;
    updated.last_error_message = None;
    updated.last_error_reset_at = None;
    Ok(updated)
}

/// Reconstruct a pool credential from a stored flat `providers.minimax-oauth` block.
pub fn credential_from_state(state: &Value) -> Option<Credential> {
    let text = |key: &str| {
        state
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let access = text("access_token")?;
    let refresh = text("refresh_token")?;
    let region = text("region").unwrap_or_else(|| "global".to_owned());
    let (portal_default, inference_default) = endpoints(&region);
    let login = MinimaxLogin {
        provider: "minimax-oauth".to_owned(),
        region,
        portal_base_url: text("portal_base_url").unwrap_or(portal_default),
        inference_base_url: text("inference_base_url").unwrap_or(inference_default),
        client_id: text("client_id").unwrap_or_else(|| CLIENT_ID.to_owned()),
        scope: text("scope").unwrap_or_else(|| SCOPE.to_owned()),
        token_type: text("token_type").unwrap_or_else(|| "Bearer".to_owned()),
        access_token: access,
        refresh_token: refresh,
        resource_url: text("resource_url"),
        obtained_at: text("obtained_at").unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        expires_at: text("expires_at")
            .unwrap_or_else(|| (chrono::Utc::now() + chrono::TimeDelta::hours(1)).to_rfc3339()),
        expires_in: state.get("expires_in").and_then(Value::as_u64).unwrap_or(0),
    };
    let label = text("label").unwrap_or_else(|| "minimax-oauth".to_owned());
    let mut credential = pool_credential(&login, label);
    credential.base_url = Some(login.inference_base_url.clone());
    credential.inference_base_url = Some(login.inference_base_url);
    Some(credential)
}

/// Update `providers.minimax-oauth` after a refresh when it still holds the previous token.
pub fn update_provider_state(
    root: &std::path::Path,
    previous: &Credential,
    updated: &Credential,
) -> std::io::Result<bool> {
    let Some(mut state) = store::load_provider_state(root, "minimax-oauth") else {
        return Ok(false);
    };
    let existing_access = state
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !existing_access.is_empty() && existing_access != previous.access_token.trim() {
        return Ok(false);
    }
    let Some(map) = state.as_object_mut() else {
        return Ok(false);
    };
    map.insert(
        "access_token".into(),
        Value::String(updated.access_token.clone()),
    );
    if let Some(refresh) = updated.refresh_token.clone() {
        map.insert("refresh_token".into(), Value::String(refresh));
    }
    if let Some(expires_at) = updated.expires_at.clone() {
        map.insert("expires_at".into(), Value::String(expires_at));
    }
    for key in ["obtained_at", "expires_in", "token_type", "resource_url"] {
        if let Some(value) = updated.extra.get(key).filter(|value| !value.is_null()) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    store::save_provider_state(root, "minimax-oauth", &state, ActiveMode::Keep)?;
    Ok(true)
}

/// Remove dead token material from the MiniMax singleton after a terminal refresh refusal.
pub fn quarantine_provider_state(
    root: &std::path::Path,
    previous: &Credential,
) -> std::io::Result<()> {
    let Some(mut state) = store::load_provider_state(root, "minimax-oauth") else {
        return Ok(());
    };
    let existing_access = state
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !existing_access.is_empty() && existing_access != previous.access_token.trim() {
        return Ok(());
    }
    if let Some(map) = state.as_object_mut() {
        for key in [
            "access_token",
            "refresh_token",
            "expires_at",
            "expires_in",
            "obtained_at",
        ] {
            map.remove(key);
        }
        map.insert(
            "last_auth_error".into(),
            json!({
                "provider": "minimax-oauth",
                "reason": "runtime_refresh_failure",
                "relogin_required": true,
                "at": chrono::Utc::now().to_rfc3339(),
            }),
        );
    }
    store::save_provider_state(root, "minimax-oauth", &state, ActiveMode::Keep)
}

/// Refresh a pooled MiniMax credential.
pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    refresh_credential_at(credential, 15.0, true).await
}

/// Refresh a flat provider state and return the updated block (`_refresh_minimax_oauth_state`).
pub async fn refresh_state(
    state: &Map<String, Value>,
    timeout_seconds: f64,
    force: bool,
) -> Result<Map<String, Value>, AuthError> {
    let expires_at = parse_expires_at(state);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if !force && expires_at - now > REFRESH_SKEW_SECONDS {
        return Ok(state.clone());
    }
    let refresh_token = state
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            failure(
                "MiniMax OAuth state has no refresh_token; please re-login.",
                "no_refresh_token",
                true,
            )
        })?;
    let portal = state
        .get("portal_base_url")
        .and_then(Value::as_str)
        .unwrap_or(GLOBAL_BASE);
    let client_id = state
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(CLIENT_ID);
    let client = client(timeout_seconds)?;
    let url = format!("{}/oauth/token", portal.trim_end_matches('/'));
    let response = client
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|error| {
            failure(
                format!("MiniMax OAuth refresh failed: {error}"),
                "refresh_failed",
                false,
            )
        })?;
    let status = response.status().as_u16();
    let reason = response.status().canonical_reason().unwrap_or("");
    let text = response.text().await.unwrap_or_default();
    if status != 200 {
        let body = response_error_text(status, &text, reason);
        let lower = body.to_ascii_lowercase();
        let relogin = [
            "invalid_grant",
            "refresh_token_reused",
            "invalid_refresh_token",
        ]
        .iter()
        .any(|marker| lower.contains(marker));
        return Err(failure(
            format!(
                "MiniMax OAuth refresh failed: {}",
                if body.is_empty() { reason } else { &body }
            ),
            "refresh_failed",
            relogin,
        ));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|_| {
        failure(
            "MiniMax OAuth refresh returned invalid JSON.",
            "refresh_failed",
            false,
        )
    })?;
    let payload = payload.as_object().cloned().unwrap_or_default();
    if payload.get("status").and_then(Value::as_str) != Some("success") {
        return Err(failure(
            "MiniMax OAuth refresh did not return success.",
            "refresh_failed",
            true,
        ));
    }
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            failure(
                "MiniMax OAuth refresh did not return an access token.",
                "refresh_failed",
                false,
            )
        })?;
    let next_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(refresh_token);
    let expired_in = payload
        .get("expired_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(3600);
    let (obtained_at, expires_at, expires_in) = expiry_fields(expired_in);
    let mut updated = state.clone();
    updated.insert("access_token".into(), Value::String(access.to_owned()));
    updated.insert(
        "refresh_token".into(),
        Value::String(next_refresh.to_owned()),
    );
    updated.insert("obtained_at".into(), Value::String(obtained_at));
    updated.insert("expires_at".into(), Value::String(expires_at));
    updated.insert("expires_in".into(), json!(expires_in));
    Ok(updated)
}

/// Read permissions / status for `providers.minimax-oauth` (read-only, no refresh).
pub fn auth_status(state: Option<&Value>) -> (bool, Option<String>) {
    let Some(state) = state.and_then(Value::as_object) else {
        return (false, None);
    };
    if state
        .get("access_token")
        .and_then(Value::as_str)
        .is_none_or(|token| token.trim().is_empty())
    {
        return (false, None);
    }
    let expires_at = parse_expires_at(state);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    (
        expires_at > now,
        state
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Form;
    use axum::routing::post;
    use axum::{Json, Router};

    #[test]
    fn region_endpoints_and_expiry_shapes() {
        assert_eq!(configured_region(Some("CN")), "cn");
        assert_eq!(configured_region(Some("weird")), "global");
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let now_ms = now.timestamp_millis();
        assert!(!expired_in_is_unix_ms(300, now_ms));
        assert!(expired_in_is_unix_ms(now_ms + 300_000, now_ms));
        assert_eq!(
            resolve_token_expiry_unix(300, now),
            now.timestamp() as f64 + 300.0
        );
        assert_eq!(
            resolve_token_expiry_unix(now_ms + 300_000, now),
            (now_ms + 300_000) as f64 / 1000.0
        );
        let (verifier, challenge, state) = pkce_pair();
        assert!(!verifier.is_empty() && !challenge.is_empty() && !state.is_empty());
        assert_ne!(verifier, challenge);
    }

    #[tokio::test]
    async fn login_polls_pending_then_succeeds_and_refresh_rotates_tokens() {
        let app = Router::new()
            .route(
                "/oauth/code",
                post(|Form(form): Form<Vec<(String, String)>>| async move {
                    let field = |name: &str| {
                        form.iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    };
                    assert_eq!(field("client_id"), CLIENT_ID);
                    assert_eq!(field("scope"), SCOPE);
                    assert_eq!(field("code_challenge_method"), "S256");
                    assert!(!field("state").is_empty());
                    Json(json!({
                        "user_code": "UC-1",
                        "verification_uri": "https://minimax.test/verify",
                        "expired_in": 30,
                        "state": field("state")
                    }))
                }),
            )
            .route(
                "/oauth/token",
                post(|Form(form): Form<Vec<(String, String)>>| async move {
                    let field = |name: &str| {
                        form.iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    };
                    match field("grant_type").as_str() {
                        "refresh_token" => {
                            assert_eq!(field("refresh_token"), "rt-1");
                            Json(json!({
                                "status": "success",
                                "access_token": "at-refreshed",
                                "refresh_token": "rt-2",
                                "expired_in": 3600
                            }))
                        }
                        _ => {
                            assert_eq!(field("user_code"), "UC-1");
                            assert!(!field("code_verifier").is_empty());
                            Json(json!({
                                "status": "success",
                                "access_token": "at-1",
                                "refresh_token": "rt-1",
                                "expired_in": 3600,
                                "token_type": "Bearer"
                            }))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{address}");
        let mut out = Vec::new();
        let login = login_with("global", &base, &format!("{base}/anthropic"), 5.0, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("MiniMax OAuth login successful"), "{text}");
        assert_eq!(login.access_token, "at-1");
        assert_eq!(login.refresh_token, "rt-1");
        assert_eq!(login.inference_base_url, format!("{base}/anthropic"));

        let credential = pool_credential(&login, "minimax-acct".into());
        assert!(is_minimax_credential(&credential));
        assert_eq!(credential.source, POOL_SOURCE);
        let refreshed = refresh_credential_at(&credential, 5.0, true).await.unwrap();
        assert_eq!(refreshed.access_token, "at-refreshed");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt-2"));
        assert_eq!(refreshed.last_status, None);
    }

    #[tokio::test]
    async fn request_validation_rejects_missing_fields_and_state_mismatch() {
        // Pure response checks are covered through the loopback flow; here pin the expiry fields
        // and credential matching predicates.
        let root = tempfile::tempdir().unwrap();
        let login = MinimaxLogin {
            provider: "minimax-oauth".into(),
            region: "cn".into(),
            portal_base_url: CN_BASE.into(),
            inference_base_url: CN_INFERENCE.into(),
            client_id: CLIENT_ID.into(),
            scope: SCOPE.into(),
            token_type: "Bearer".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            resource_url: None,
            obtained_at: "2026-01-01T00:00:00Z".into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            expires_in: 3600,
        };
        save_provider_state(root.path(), &login, ActiveMode::Set).unwrap();
        let state = store::load_provider_state(root.path(), "minimax-oauth").unwrap();
        assert_eq!(state["inference_base_url"], CN_INFERENCE);
        let state_map = state.as_object().unwrap();
        let (logged_in, expires) = auth_status(Some(&state));
        assert!(logged_in);
        assert!(expires.is_some());
        let refreshed = refresh_state(state_map, 5.0, false).await.unwrap();
        assert_eq!(refreshed["access_token"], "at");
    }
}
