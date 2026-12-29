//! xAI Grok OAuth: OIDC discovery, RFC 8628 device-code login, refresh-token rotation and the
//! persisted auth-store state, as upstream `hermes_cli/auth_xai.py`.
//!
//! Every endpoint is injectable for loopback tests through explicit `*_with` functions or the
//! `HERMES_XAI_OAUTH_*` environment overrides. Cached discovery endpoints are re-validated
//! before use: HTTPS on `x.ai`/`*.x.ai` (plain loopback HTTP is accepted for local tests).

use std::io::Write;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::AuthError;
use super::store::{self, ActiveMode};
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const ISSUER: &str = "https://auth.x.ai";
pub const DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
pub const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
pub const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const REFRESH_SKEW_SECONDS: f64 = 3600.0;
pub const DEVICE_CODE_SOURCE: &str = "manual:device_code";
pub const AUTH_MODE: &str = "oauth_device_code";
const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const RELOGIN: &str = "Re-authenticate with `hermes model`.";

fn failure(message: impl Into<String>, code: impl Into<String>, terminal: bool) -> AuthError {
    AuthError {
        message: message.into(),
        code: Some(code.into()),
        terminal,
    }
}

fn transport(error: &reqwest::Error) -> AuthError {
    let mut text = error.to_string();
    if let Some(url) = error.url() {
        text = text.replace(url.as_str(), "<xai>");
    }
    failure(
        format!("xAI OAuth request failed: {text}"),
        "xai_discovery_failed",
        false,
    )
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// The OIDC discovery endpoint (loopback tests override `HERMES_XAI_OAUTH_DISCOVERY_URL`).
pub fn discovery_url() -> String {
    if let Some(url) = env_first(&["HERMES_XAI_OAUTH_DISCOVERY_URL", "XAI_OAUTH_DISCOVERY_URL"]) {
        return url;
    }
    if let Some(issuer) = env_first(&["HERMES_XAI_OAUTH_ISSUER", "XAI_OAUTH_ISSUER"]) {
        return format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
    }
    DISCOVERY_URL.to_owned()
}

/// The device-code endpoint. When discovery is overridden to a loopback origin without an
/// explicit device URL, derive `{origin}/oauth2/device/code` from it.
pub fn device_code_url() -> String {
    if let Some(url) = env_first(&[
        "HERMES_XAI_OAUTH_DEVICE_CODE_URL",
        "HERMES_XAI_OAUTH_DEVICE_URL",
        "XAI_OAUTH_DEVICE_CODE_URL",
    ]) {
        return url;
    }
    let discovery = discovery_url();
    let default_discovery = discovery == DISCOVERY_URL
        || discovery == format!("{ISSUER}/.well-known/openid-configuration");
    if !default_discovery
        && let Ok(parsed) = reqwest::Url::parse(&discovery)
        && let Some(origin) = origin_of(&parsed)
    {
        return format!("{origin}/oauth2/device/code");
    }
    DEVICE_CODE_URL.to_owned()
}

/// The cached or configured token endpoint (discovery's `token_endpoint` wins at refresh time).
pub fn token_url() -> Option<String> {
    env_first(&["HERMES_XAI_OAUTH_TOKEN_URL", "XAI_OAUTH_TOKEN_URL"])
}

/// The OAuth inference base URL, origin-pinned.
pub fn base_url() -> String {
    let candidate = env_first(&["HERMES_XAI_BASE_URL", "XAI_BASE_URL"]);
    validate_inference_base_url(candidate.as_deref().unwrap_or(""), DEFAULT_BASE_URL)
}

fn origin_of(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?;
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some(format!("{}://{host}{port}", url.scheme()))
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn url_problem(url: &str) -> Option<&'static str> {
    let parsed = match reqwest::Url::parse(url) {
        Ok(parsed) => parsed,
        Err(_) => return Some("malformed"),
    };
    if parsed.username() != "" || parsed.password().is_some() || url.contains('\\') {
        return Some("authority");
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if parsed.scheme() == "https" {
        if host.is_empty() {
            return Some("host");
        }
        return (!(host == "x.ai" || host.ends_with(".x.ai"))).then_some("origin");
    }
    if parsed.scheme() == "http" && is_loopback_host(&host) {
        return None;
    }
    if host.is_empty() {
        return Some("host");
    }
    Some("scheme")
}

/// Refuse a cached discovery endpoint that is not HTTPS on the xAI origin (or loopback HTTP).
pub fn validate_oauth_endpoint(url: &str, field: &str) -> Result<String, AuthError> {
    match url_problem(url.trim()) {
        None => Ok(url.trim().to_owned()),
        Some("authority") => Err(failure(
            format!(
                "xAI OIDC discovery {field} has userinfo or a backslash in its authority, so it is not on the xAI origin; re-authenticate with `hermes model` to re-fetch."
            ),
            "xai_discovery_invalid",
            false,
        )),
        Some("scheme") => Err(failure(
            format!("xAI OIDC discovery returned a non-HTTPS {field}."),
            "xai_discovery_invalid",
            false,
        )),
        Some("origin") => Err(failure(
            format!(
                "xAI OIDC discovery {field} host is not on the xAI origin (expected x.ai or a *.x.ai subdomain). Refusing to use a cached endpoint; re-authenticate with `hermes model` to re-fetch."
            ),
            "xai_discovery_invalid",
            false,
        )),
        Some("host") => Err(failure(
            format!("xAI OIDC discovery {field} is missing a hostname."),
            "xai_discovery_invalid",
            false,
        )),
        _ => Err(failure(
            format!("xAI OIDC discovery {field} is not a valid URL."),
            "xai_discovery_invalid",
            false,
        )),
    }
}

/// Pin the OAuth inference base URL to an xAI origin; warn and use `fallback` on rejection.
pub fn validate_inference_base_url(value: &str, fallback: &str) -> String {
    let candidate = value.trim().trim_end_matches('/');
    if candidate.is_empty() {
        return fallback.trim_end_matches('/').to_owned();
    }
    let parsed = match reqwest::Url::parse(candidate) {
        Ok(parsed) => parsed,
        Err(_) => {
            eprintln!(
                "Ignoring malformed xAI base_url override; using {} instead.",
                fallback
            );
            return fallback.trim_end_matches('/').to_owned();
        }
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let allowed = parsed.username().is_empty()
        && parsed.password().is_none()
        && !candidate.contains('\\')
        && ((parsed.scheme() == "https" && (host == "x.ai" || host.ends_with(".x.ai")))
            || (parsed.scheme() == "http" && is_loopback_host(&host)));
    if allowed {
        candidate.to_owned()
    } else {
        eprintln!(
            "Refusing xAI base_url override {} — not on the xAI origin. Falling back to {}.",
            parsed.origin().ascii_serialization(),
            fallback
        );
        fallback.trim_end_matches('/').to_owned()
    }
}

/// Discovery endpoints returned by the OIDC configuration document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Discovery {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub device_authorization_endpoint: Option<String>,
}

fn client(timeout_seconds: f64) -> Result<reqwest::Client, AuthError> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        15.0
    };
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| transport(&error))
}

/// `_xai_oauth_discovery` against an explicit URL.
pub async fn discover_with(
    client: &reqwest::Client,
    url: &str,
    timeout_seconds: f64,
) -> Result<Discovery, AuthError> {
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs_f64(timeout_seconds.max(1.0)))
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(failure(
            format!("xAI OIDC discovery returned status {status}."),
            "xai_discovery_failed",
            false,
        ));
    }
    let payload: Value = response.json().await.map_err(|error| {
        failure(
            format!("xAI OIDC discovery returned invalid JSON: {error}"),
            "xai_discovery_invalid_json",
            false,
        )
    })?;
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let (Some(authorization_endpoint), Some(token_endpoint)) =
        (text("authorization_endpoint"), text("token_endpoint"))
    else {
        return Err(failure(
            "xAI OIDC discovery response was missing required endpoints.",
            "xai_discovery_incomplete",
            false,
        ));
    };
    let authorization_endpoint =
        validate_oauth_endpoint(&authorization_endpoint, "authorization_endpoint")?;
    let token_endpoint = validate_oauth_endpoint(&token_endpoint, "token_endpoint")?;
    let device_authorization_endpoint = match text("device_authorization_endpoint") {
        Some(url) => Some(validate_oauth_endpoint(
            &url,
            "device_authorization_endpoint",
        )?),
        None => None,
    };
    Ok(Discovery {
        authorization_endpoint,
        token_endpoint,
        device_authorization_endpoint,
    })
}

/// Discovery against the configured endpoint.
pub async fn discover(timeout_seconds: f64) -> Result<Discovery, AuthError> {
    let url = discovery_url();
    let client = client(timeout_seconds)?;
    discover_with(&client, &url, timeout_seconds).await
}

/// The device-code response (`_xai_oauth_request_device_code`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

fn field_text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn field_seconds(value: &Value, key: &str) -> u64 {
    match value.get(key) {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value.max(0.0) as u64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

pub async fn request_device_code_with(
    client: &reqwest::Client,
    url: &str,
    client_id: &str,
    scope: &str,
) -> Result<DeviceCode, AuthError> {
    let response = client
        .post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[("client_id", client_id), ("scope", scope)])
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status != 200 {
        let suffix = if body.trim().is_empty() {
            String::new()
        } else {
            format!(" Response: {}", body.trim())
        };
        return Err(failure(
            format!("xAI device-code request failed (HTTP {status}).{suffix}"),
            "device_code_request_failed",
            false,
        ));
    }
    let payload: Value = serde_json::from_str(&body).map_err(|_| {
        failure(
            "xAI device-code response was not JSON.",
            "device_code_invalid",
            false,
        )
    })?;
    let required = [
        "device_code",
        "user_code",
        "verification_uri",
        "verification_uri_complete",
        "expires_in",
        "interval",
    ];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|key| payload.get(*key).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(failure(
            format!(
                "xAI device-code response missing fields: {}",
                missing.join(", ")
            ),
            "device_code_invalid",
            false,
        ));
    }
    Ok(DeviceCode {
        device_code: field_text(&payload, "device_code"),
        user_code: field_text(&payload, "user_code"),
        verification_uri: field_text(&payload, "verification_uri"),
        verification_uri_complete: field_text(&payload, "verification_uri_complete"),
        expires_in: field_seconds(&payload, "expires_in"),
        interval: field_seconds(&payload, "interval"),
    })
}

async fn sleep_until(seconds: u64, deadline: Instant) {
    let wake = Instant::now() + Duration::from_secs(seconds.max(1));
    tokio::time::sleep_until(wake.min(deadline)).await;
}

/// One non-blocking device-token poll result for in-app login flows.
#[derive(Clone, Debug, PartialEq)]
pub enum DeviceTokenPoll {
    Pending,
    SlowDown,
    Approved(Map<String, Value>),
}

/// Poll the device token endpoint once (dashboard/browser flows own their poll cadence).
pub async fn poll_device_token_once(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DeviceTokenPoll, AuthError> {
    let response = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", DEVICE_CODE_GRANT_TYPE),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status == 200 {
        let payload: Value = serde_json::from_str(&body).map_err(|_| {
            failure(
                "xAI device-code token response was not JSON.",
                "xai_device_token_invalid",
                false,
            )
        })?;
        let Value::Object(payload) = payload else {
            return Err(failure(
                "xAI device-code token response was not a JSON object.",
                "xai_device_token_invalid",
                false,
            ));
        };
        for field in ["access_token", "refresh_token"] {
            if payload
                .get(field)
                .and_then(Value::as_str)
                .is_none_or(|value| value.is_empty())
            {
                return Err(failure(
                    format!("xAI device-code token response did not include {field}."),
                    "xai_device_token_invalid",
                    false,
                ));
            }
        }
        return Ok(DeviceTokenPoll::Approved(payload));
    }
    let Some(Value::Object(error)) = serde_json::from_str::<Value>(&body).ok() else {
        return Err(failure(
            format!("xAI device-code token polling failed with HTTP {status}."),
            "xai_device_token_failed",
            false,
        ));
    };
    match error.get("error").and_then(Value::as_str).unwrap_or("") {
        "authorization_pending" => Ok(DeviceTokenPoll::Pending),
        "slow_down" => Ok(DeviceTokenPoll::SlowDown),
        code => {
            let description = error
                .get("error_description")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .or_else(|| error.get("error").and_then(Value::as_str))
                .unwrap_or("unknown error");
            Err(failure(
                format!("xAI device-code token polling failed: {description}"),
                code,
                false,
            ))
        }
    }
}

/// Build an [`XaiLogin`] from a device-token success payload and routing metadata.
pub fn login_from_token_payload(
    payload: &Map<String, Value>,
    token_endpoint: &str,
    base_url: &str,
) -> Result<XaiLogin, AuthError> {
    let access_token = field_text(&Value::Object(payload.clone()), "access_token");
    let refresh_token = field_text(&Value::Object(payload.clone()), "refresh_token");
    if access_token.is_empty() || refresh_token.is_empty() {
        return Err(failure(
            "xAI device-code token response was missing required tokens.",
            "xai_device_token_invalid",
            false,
        ));
    }
    Ok(XaiLogin {
        access_token,
        refresh_token,
        id_token: field_text(&Value::Object(payload.clone()), "id_token"),
        expires_in: payload.get("expires_in").and_then(Value::as_u64),
        token_type: payload
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("Bearer")
            .to_owned(),
        token_endpoint: token_endpoint.to_owned(),
        base_url: base_url.to_owned(),
        last_refresh: chrono::Utc::now().to_rfc3339(),
        source: DEVICE_CODE_SOURCE.to_owned(),
    })
}

/// Poll the device token endpoint until approved, denied, or expired.
pub async fn poll_device_token(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    device_code: &str,
    expires_in: u64,
    poll_interval: u64,
) -> Result<Map<String, Value>, AuthError> {
    let deadline = Instant::now() + Duration::from_secs(expires_in.max(1));
    let mut interval = poll_interval.clamp(1, 30);
    while Instant::now() < deadline {
        let response = client
            .post(token_endpoint)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("grant_type", DEVICE_CODE_GRANT_TYPE),
                ("client_id", client_id),
                ("device_code", device_code),
            ])
            .send()
            .await
            .map_err(|error| transport(&error))?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if status == 200 {
            let payload: Value = serde_json::from_str(&body).map_err(|_| {
                failure(
                    "xAI device-code token response was not JSON.",
                    "xai_device_token_invalid",
                    false,
                )
            })?;
            let Value::Object(payload) = payload else {
                return Err(failure(
                    "xAI device-code token response was not a JSON object.",
                    "xai_device_token_invalid",
                    false,
                ));
            };
            for field in ["access_token", "refresh_token"] {
                if payload
                    .get(field)
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.is_empty())
                {
                    let article = if field.starts_with('a') { "an" } else { "a" };
                    return Err(failure(
                        format!(
                            "xAI device-code token response did not include {article} {field}."
                        ),
                        "xai_device_token_invalid",
                        false,
                    ));
                }
            }
            return Ok(payload);
        }
        let parsed = serde_json::from_str::<Value>(&body).ok();
        let Some(Value::Object(error)) = parsed else {
            return Err(failure(
                "xAI device-code token polling returned a non-JSON error response.",
                "xai_device_token_failed",
                false,
            ));
        };
        let code = error.get("error").and_then(Value::as_str).unwrap_or("");
        match code {
            "authorization_pending" => sleep_until(interval, deadline).await,
            "slow_down" => {
                interval = (interval + 1).min(30);
                sleep_until(interval, deadline).await;
            }
            _ => {
                let description = error
                    .get("error_description")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| error.get("error").and_then(Value::as_str))
                    .unwrap_or("unknown error");
                return Err(failure(
                    format!("xAI device-code token polling failed: {description}"),
                    "xai_device_token_failed",
                    false,
                ));
            }
        }
    }
    Err(failure(
        "Timed out waiting for xAI device authorization.",
        "device_code_timeout",
        false,
    ))
}

/// `_xai_oauth_device_code_login` result.
#[derive(Clone, Debug, PartialEq)]
pub struct XaiLogin {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_in: Option<u64>,
    pub token_type: String,
    pub token_endpoint: String,
    pub base_url: String,
    pub last_refresh: String,
    pub source: String,
}

/// Token block persisted inside `providers.xai-oauth` (`_xai_tokens_from_payload`).
pub fn tokens_from_payload(
    payload: &Map<String, Value>,
    access_token: &str,
    fallback_refresh: &str,
) -> Map<String, Value> {
    let refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .unwrap_or(fallback_refresh);
    let token_type = payload
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Bearer");
    let mut tokens = Map::new();
    tokens.insert(
        "access_token".into(),
        Value::String(access_token.to_owned()),
    );
    tokens.insert("refresh_token".into(), Value::String(refresh.to_owned()));
    tokens.insert(
        "id_token".into(),
        Value::String(field_text(&Value::Object(payload.clone()), "id_token")),
    );
    if let Some(expires_in) = payload.get("expires_in") {
        tokens.insert("expires_in".into(), expires_in.clone());
    }
    tokens.insert("token_type".into(), Value::String(token_type.to_owned()));
    tokens
}

/// Run the xAI device-code login with explicit endpoints and output.
pub async fn device_code_login_with(
    discovery_url: &str,
    device_url: Option<&str>,
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<XaiLogin, AuthError> {
    let client = client(timeout_seconds.max(20.0))?;
    let discovery = discover_with(&client, discovery_url, timeout_seconds.max(20.0)).await?;
    let device_endpoint = match device_url
        .map(str::trim)
        .filter(|url| !url.is_empty() && *url != DEVICE_CODE_URL)
    {
        Some(url) => url.to_owned(),
        None => {
            if let Some(endpoint) = discovery.device_authorization_endpoint.clone() {
                endpoint
            } else if discovery_url != DISCOVERY_URL
                && discovery_url != format!("{ISSUER}/.well-known/openid-configuration")
                && let Ok(parsed) = reqwest::Url::parse(discovery_url)
                && let Some(origin) = origin_of(&parsed)
            {
                format!("{origin}/oauth2/device/code")
            } else {
                DEVICE_CODE_URL.to_owned()
            }
        }
    };
    let device = request_device_code_with(&client, &device_endpoint, CLIENT_ID, SCOPE).await?;
    let verification = if device.verification_uri_complete.is_empty() {
        device.verification_uri.as_str()
    } else {
        device.verification_uri_complete.as_str()
    };
    let _ = writeln!(out);
    let _ = writeln!(out, "To continue:");
    let _ = writeln!(out, "  1. Open: {verification}");
    let _ = writeln!(out, "  2. If prompted, enter code: {}", device.user_code);
    let interval = device.interval.max(1);
    let _ = writeln!(out, "Waiting for approval (polling every {interval}s)...");
    let _ = out.flush();
    let payload = poll_device_token(
        &client,
        &discovery.token_endpoint,
        CLIENT_ID,
        &device.device_code,
        device.expires_in,
        device.interval,
    )
    .await?;
    login_from_token_payload(&payload, &discovery.token_endpoint, &base_url())
}

/// Run the xAI device-code login against the configured endpoints.
pub async fn device_code_login(
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<XaiLogin, AuthError> {
    let discovery = discovery_url();
    let device = device_code_url();
    device_code_login_with(&discovery, Some(&device), timeout_seconds, out).await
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

/// `exp` claim of a JWT-shaped access token, or `None` when absent/undecodable.
pub fn jwt_exp(token: &str) -> Option<f64> {
    if token.matches('.').count() < 2 {
        return None;
    }
    let payload = token.split('.').nth(1)?;
    let decoded = base64url_decode(payload)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.get("exp").and_then(Value::as_f64)
}

pub fn is_expiring_with_skew(token: &str, skew_seconds: f64, now: f64) -> bool {
    jwt_exp(token).is_some_and(|exp| exp <= now + skew_seconds.max(0.0))
}

/// `_xai_proactive_refresh_skew_seconds`: short-lived device-code JWTs refresh only 2 min early.
pub fn proactive_refresh_skew(token: &str, now: f64) -> f64 {
    let Some(exp) = jwt_exp(token) else {
        return REFRESH_SKEW_SECONDS;
    };
    let remaining = exp - now;
    if remaining > 0.0 && remaining <= 45.0 * 60.0 {
        120.0_f64.min(REFRESH_SKEW_SECONDS)
    } else {
        REFRESH_SKEW_SECONDS
    }
}

/// `refresh_xai_oauth_pure`: POST the refresh grant against `token_endpoint`.
pub async fn refresh_pure_with(
    token_endpoint: &str,
    refresh_token: &str,
    timeout_seconds: f64,
) -> Result<XaiLogin, AuthError> {
    let refresh = refresh_token.trim();
    if refresh.is_empty() {
        return Err(failure(
            format!("xAI OAuth is missing refresh_token. {RELOGIN}"),
            "xai_auth_missing_refresh_token",
            true,
        ));
    }
    let endpoint = validate_oauth_endpoint(token_endpoint, "token_endpoint")?;
    let client = client(timeout_seconds.max(5.0))?;
    let response = client
        .post(&endpoint)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", refresh),
        ])
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status != 200 {
        let detail = body.trim();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" Response: {detail}")
        };
        if status == 403 {
            return Err(failure(
                format!(
                    "xAI token refresh failed with HTTP 403.{suffix} This OAuth account is not authorized for xAI API access — xAI may be restricting API/OAuth use to specific SuperGrok tiers despite the in-app subscription being active. Re-logging in won't change that; set `XAI_API_KEY` and switch to `provider: xai` (API-key path) if available, or upgrade your subscription at https://x.ai/grok."
                ),
                "xai_oauth_tier_denied",
                false,
            ));
        }
        return Err(failure(
            format!("xAI token refresh failed.{suffix}"),
            "xai_refresh_failed",
            matches!(status, 400 | 401),
        ));
    }
    let payload: Value = serde_json::from_str(&body).map_err(|error| {
        failure(
            format!("xAI token refresh returned invalid JSON: {error}"),
            "xai_refresh_invalid_json",
            false,
        )
    })?;
    let Value::Object(payload) = payload else {
        return Err(failure(
            "xAI token refresh response was not a JSON object.",
            "xai_refresh_invalid_response",
            false,
        ));
    };
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if access.is_empty() {
        return Err(failure(
            "xAI token refresh response was missing access_token.",
            "xai_refresh_missing_access_token",
            false,
        ));
    }
    let next_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .unwrap_or(refresh);
    Ok(XaiLogin {
        access_token: access.to_owned(),
        refresh_token: next_refresh.to_owned(),
        id_token: field_text(&Value::Object(payload.clone()), "id_token"),
        expires_in: payload.get("expires_in").and_then(Value::as_u64),
        token_type: payload
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("Bearer")
            .to_owned(),
        token_endpoint: endpoint,
        base_url: base_url(),
        last_refresh: chrono::Utc::now().to_rfc3339(),
        source: DEVICE_CODE_SOURCE.to_owned(),
    })
}

/// Resolve a cached token endpoint, re-discovering when empty/retired.
pub async fn resolve_token_endpoint(
    cached: Option<&str>,
    timeout_seconds: f64,
) -> Result<String, AuthError> {
    if let Some(endpoint) = cached
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
    {
        let parsed = reqwest::Url::parse(endpoint).ok();
        let retired = parsed.as_ref().is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("auth.x.ai")
                && matches!(url.path(), "/oauth/token" | "/oauth/token/")
                && url.query().is_none()
        });
        if !retired && url_problem(endpoint).is_none() {
            return validate_oauth_endpoint(endpoint, "token_endpoint");
        }
    }
    if let Some(configured) = token_url() {
        return validate_oauth_endpoint(&configured, "token_endpoint");
    }
    Ok(discover(timeout_seconds).await?.token_endpoint)
}

/// Build the pool entry a xAI login mints.
pub fn pool_credential(login: &XaiLogin, label: String) -> Credential {
    let mut credential = Credential::api_key(
        label,
        login.access_token.clone(),
        Some(login.base_url.clone()),
    );
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = login.source.clone();
    credential.refresh_token = Some(login.refresh_token.clone());
    credential.last_refresh = Some(login.last_refresh.clone());
    credential.expires_at = expires_at(login);
    credential
        .extra
        .insert("provider".to_owned(), Value::String("xai-oauth".to_owned()));
    credential
        .extra
        .insert("auth_mode".to_owned(), Value::String(AUTH_MODE.to_owned()));
    credential
        .extra
        .insert("client_id".to_owned(), Value::String(CLIENT_ID.to_owned()));
    credential.extra.insert(
        "token_type".to_owned(),
        Value::String(login.token_type.clone()),
    );
    if !login.id_token.is_empty() {
        credential
            .extra
            .insert("id_token".to_owned(), Value::String(login.id_token.clone()));
    }
    if login.expires_in.is_some() {
        credential
            .extra
            .insert("expires_in".to_owned(), json!(login.expires_in));
    }
    credential.extra.insert(
        "discovery".to_owned(),
        json!({"token_endpoint": login.token_endpoint}),
    );
    credential.extra.insert(
        "token_endpoint".to_owned(),
        Value::String(login.token_endpoint.clone()),
    );
    credential
}

fn expires_at(login: &XaiLogin) -> Option<String> {
    if let Some(exp) = jwt_exp(&login.access_token) {
        return chrono::DateTime::from_timestamp(exp as i64, 0).map(|at| at.to_rfc3339());
    }
    login
        .expires_in
        .map(|seconds| chrono::Utc::now() + chrono::TimeDelta::seconds(seconds as i64))
        .map(|at| at.to_rfc3339())
}

/// The flat `providers.xai-oauth` auth-store block for `login`.
pub fn provider_state(login: &XaiLogin) -> Value {
    let mut tokens = Map::new();
    tokens.insert(
        "access_token".into(),
        Value::String(login.access_token.clone()),
    );
    tokens.insert(
        "refresh_token".into(),
        Value::String(login.refresh_token.clone()),
    );
    tokens.insert("id_token".into(), Value::String(login.id_token.clone()));
    if let Some(expires_in) = login.expires_in {
        tokens.insert("expires_in".into(), json!(expires_in));
    }
    tokens.insert("token_type".into(), Value::String(login.token_type.clone()));
    json!({
        "tokens": Value::Object(tokens),
        "last_refresh": login.last_refresh,
        "auth_mode": AUTH_MODE,
        "base_url": login.base_url,
        "discovery": {"token_endpoint": login.token_endpoint},
    })
}

/// Persist `login` into `providers.xai-oauth`.
pub fn save_provider_state(
    root: &std::path::Path,
    login: &XaiLogin,
    active: ActiveMode,
) -> std::io::Result<()> {
    store::save_provider_state(root, "xai-oauth", &provider_state(login), active)
}

/// Whether a pool credential belongs to the xAI OAuth login.
pub fn is_xai_credential(credential: &Credential) -> bool {
    if credential.auth_type != AUTH_TYPE_OAUTH
        || credential
            .refresh_token
            .as_deref()
            .is_none_or(|token| token.trim().is_empty())
    {
        return false;
    }
    credential.extra.get("provider").and_then(Value::as_str) == Some("xai-oauth")
        || credential.extra.get("auth_mode").and_then(Value::as_str) == Some(AUTH_MODE)
        || (matches!(
            credential.source.as_str(),
            DEVICE_CODE_SOURCE | "device_code"
        ) && credential
            .base_url
            .as_deref()
            .is_some_and(|url| url.contains("x.ai")))
}

/// Reconstruct a pool credential from a stored `providers.xai-oauth` block.
pub fn credential_from_state(state: &Value) -> Option<Credential> {
    let tokens = state.get("tokens")?;
    let access = field_text(tokens, "access_token");
    if access.is_empty() {
        return None;
    }
    let refresh = field_text(tokens, "refresh_token");
    if refresh.is_empty() {
        return None;
    }
    let discovery_endpoint = state
        .get("discovery")
        .and_then(|discovery| discovery.get("token_endpoint"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_owned);
    let token_endpoint = discovery_endpoint
        .or_else(|| {
            state
                .get("token_endpoint")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|endpoint| !endpoint.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let token_type = {
        let value = field_text(tokens, "token_type");
        if value.is_empty() {
            "Bearer".to_owned()
        } else {
            value
        }
    };
    let state_base_url = field_text(state, "base_url");
    let last_refresh = {
        let value = field_text(state, "last_refresh");
        if value.is_empty() {
            chrono::Utc::now().to_rfc3339()
        } else {
            value
        }
    };
    let login = XaiLogin {
        access_token: access,
        refresh_token: refresh,
        id_token: field_text(tokens, "id_token"),
        expires_in: tokens.get("expires_in").and_then(Value::as_u64),
        token_type,
        token_endpoint,
        base_url: state_base_url.trim_end_matches('/').to_owned(),
        last_refresh,
        source: DEVICE_CODE_SOURCE.to_owned(),
    };
    let base = if login.base_url.is_empty() {
        base_url()
    } else {
        login.base_url.clone()
    };
    let label = field_text(state, "label");
    let login = XaiLogin {
        base_url: base,
        ..login
    };
    let mut credential = pool_credential(
        &login,
        if label.is_empty() {
            "xai-oauth".to_owned()
        } else {
            label
        },
    );
    if credential.expires_at.is_none() {
        credential.expires_at = state
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    Some(credential)
}

/// Update `providers.xai-oauth` after a refresh when it still holds the previous token.
pub fn update_provider_state(
    root: &std::path::Path,
    previous: &Credential,
    updated: &Credential,
) -> std::io::Result<bool> {
    let Some(mut state) = store::load_provider_state(root, "xai-oauth") else {
        return Ok(false);
    };
    let existing_access = state
        .get("tokens")
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !existing_access.is_empty() && existing_access != previous.access_token.trim() {
        return Ok(false);
    }
    let tokens = state
        .get_mut("tokens")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing tokens"))?;
    tokens.insert(
        "access_token".into(),
        Value::String(updated.access_token.clone()),
    );
    if let Some(refresh) = updated.refresh_token.clone() {
        tokens.insert("refresh_token".into(), Value::String(refresh));
    }
    if let Some(id_token) = updated.extra.get("id_token").and_then(Value::as_str) {
        tokens.insert("id_token".into(), Value::String(id_token.to_owned()));
    }
    if let Some(token_type) = updated.extra.get("token_type").and_then(Value::as_str) {
        tokens.insert("token_type".into(), Value::String(token_type.to_owned()));
    }
    if let Some(last_refresh) = updated.last_refresh.clone() {
        state["last_refresh"] = Value::String(last_refresh);
    }
    if let Some(endpoint) = updated
        .extra
        .get("token_endpoint")
        .and_then(Value::as_str)
        .or_else(|| {
            updated
                .extra
                .get("discovery")
                .and_then(|discovery| discovery.get("token_endpoint"))
                .and_then(Value::as_str)
        })
    {
        state["token_endpoint"] = Value::String(endpoint.to_owned());
        state["discovery"] = json!({"token_endpoint": endpoint});
    }
    store::save_provider_state(root, "xai-oauth", &state, ActiveMode::Keep)?;
    Ok(true)
}

/// Remove dead token material from the xAI singleton after a terminal refresh refusal.
pub fn quarantine_provider_state(
    root: &std::path::Path,
    previous: &Credential,
) -> std::io::Result<()> {
    let Some(mut state) = store::load_provider_state(root, "xai-oauth") else {
        return Ok(());
    };
    let existing_access = state
        .get("tokens")
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !existing_access.is_empty() && existing_access != previous.access_token.trim() {
        return Ok(());
    }
    if let Some(map) = state.as_object_mut() {
        map.remove("tokens");
        map.insert(
            "last_auth_error".into(),
            json!({
                "provider": "xai-oauth",
                "reason": "runtime_refresh_failure",
                "relogin_required": true,
                "at": chrono::Utc::now().to_rfc3339(),
            }),
        );
    }
    store::save_provider_state(root, "xai-oauth", &state, ActiveMode::Keep)
}

/// Refresh a pooled xAI credential.
pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    let cached = credential
        .extra
        .get("token_endpoint")
        .and_then(Value::as_str)
        .or_else(|| {
            credential
                .extra
                .get("discovery")
                .and_then(|discovery| discovery.get("token_endpoint"))
                .and_then(Value::as_str)
        });
    let endpoint = resolve_token_endpoint(cached, 20.0).await?;
    let refreshed = refresh_pure_with(
        &endpoint,
        credential.refresh_token.as_deref().unwrap_or_default(),
        20.0,
    )
    .await?;
    let mut updated = credential.clone();
    updated.access_token.clone_from(&refreshed.access_token);
    updated.refresh_token = Some(refreshed.refresh_token.clone());
    updated.last_refresh = Some(refreshed.last_refresh.clone());
    updated.expires_at = expires_at(&refreshed);
    if !refreshed.id_token.is_empty() {
        updated.extra.insert(
            "id_token".to_owned(),
            Value::String(refreshed.id_token.clone()),
        );
    }
    updated
        .extra
        .insert("token_type".to_owned(), Value::String(refreshed.token_type));
    updated
        .extra
        .insert("token_endpoint".to_owned(), Value::String(endpoint.clone()));
    updated
        .extra
        .insert("discovery".to_owned(), json!({"token_endpoint": endpoint}));
    updated.last_status = None;
    updated.last_status_at = None;
    updated.last_error_code = None;
    updated.last_error_reason = None;
    updated.last_error_message = None;
    updated.last_error_reset_at = None;
    Ok(updated)
}

#[cfg(test)]
mod tests;
