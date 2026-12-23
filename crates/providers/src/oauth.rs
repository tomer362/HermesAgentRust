//! OAuth device-code login (RFC 8628) and the refresh-token grant, as upstream's
//! `hermes_cli/auth_device_flow.py` and `auth_nous.py` run them for the Nous Portal.
//!
//! The device flow asks the portal for a code, prints the "To continue" block, then polls the
//! token endpoint: `authorization_pending` waits one interval, `slow_down` adds a second (capped
//! at 30), a non-JSON 408/429/5xx backs off (honouring `Retry-After`, capped at 60 s) and every
//! other error ends the login with upstream's plain-language copy. The Nous poll interval is
//! capped at one second.

use std::io::Write;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const DEFAULT_NOUS_PORTAL_URL: &str = "https://portal.nousresearch.com";
pub const DEFAULT_NOUS_INFERENCE_URL: &str = "https://inference-api.nousresearch.com/v1";
pub const DEFAULT_NOUS_CLIENT_ID: &str = "hermes-cli";
pub const DEFAULT_NOUS_SCOPE: &str = "inference:invoke";
pub mod anthropic;
pub mod codex;
pub mod minimax;
pub mod openrouter;
pub mod pkce;
pub mod qwen;
pub mod store;
pub mod xai;

pub const NOUS_DEVICE_CODE_SOURCE: &str = "device_code";
/// Refresh an access token this long before it expires.
pub const ACCESS_TOKEN_REFRESH_SKEW_SECONDS: f64 = 120.0;
const DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS: u64 = 1;
const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const RETRY_COMMAND: &str = "hermes portal";

/// A failed login or refresh. `terminal` means the grant itself is gone (re-login required).
#[derive(Debug)]
pub struct AuthError {
    pub message: String,
    pub code: Option<String>,
    pub terminal: bool,
}

impl AuthError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            terminal: false,
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuthError {}

fn transport(error: &reqwest::Error) -> AuthError {
    AuthError::new(format!(
        "Could not reach the Nous Portal: {}",
        error_text(error)
    ))
}

fn error_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    if let Some(url) = error.url() {
        text = text.replace(url.as_str(), "<portal>");
    }
    text
}

/// The portal's answer to a device-code request.
#[derive(Clone, Debug)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// Open `url` in the user's browser; false when no opener could be started.
pub fn open_browser(url: &str) -> bool {
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(windows) {
        // No shell: `cmd` would split the URL at `&`.
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// `_is_remote_session`: an SSH login cannot open a local browser.
pub fn is_remote_session() -> bool {
    ["SSH_CLIENT", "SSH_TTY", "SSH_CONNECTION"]
        .iter()
        .any(|name| hermes_config::credentials::get(name).is_some_and(|value| !value.is_empty()))
}

/// Per-login knobs (`--timeout`, `--no-browser`).
#[derive(Clone, Copy, Debug)]
pub struct LoginOptions {
    pub timeout_seconds: f64,
    pub open_browser: bool,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            timeout_seconds: 15.0,
            open_browser: false,
        }
    }
}

fn http_client() -> Result<reqwest::Client, AuthError> {
    http_client_with(15.0)
}

fn http_client_with(timeout_seconds: f64) -> Result<reqwest::Client, AuthError> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        15.0
    };
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .build()
        .map_err(|error| transport(&error))
}

fn field_text(data: &Value, key: &str) -> String {
    match data.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn field_seconds(data: &Value, key: &str) -> u64 {
    match data.get(key) {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value.max(0.0) as u64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// `_request_device_code`: POST `{portal}/api/oauth/device/code`.
pub async fn request_device_code(
    client: &reqwest::Client,
    portal: &str,
    client_id: &str,
    scope: Option<&str>,
) -> Result<DeviceCode, AuthError> {
    let mut form = vec![("client_id", client_id)];
    if let Some(scope) = scope {
        form.push(("scope", scope));
    }
    let response = client
        .post(format!("{portal}/api/oauth/device/code"))
        .form(&form)
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(AuthError::new(format!(
            "The Nous Portal refused the device-code request (HTTP {}).",
            status.as_u16()
        )));
    }
    let data: Value = response
        .json()
        .await
        .map_err(|_| AuthError::new("Device code response was not JSON"))?;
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
        .filter(|key| data.get(key).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(AuthError::new(format!(
            "Device code response missing fields: {}",
            missing.join(", ")
        )));
    }
    Ok(DeviceCode {
        device_code: field_text(&data, "device_code"),
        user_code: field_text(&data, "user_code"),
        verification_uri: field_text(&data, "verification_uri"),
        verification_uri_complete: field_text(&data, "verification_uri_complete"),
        expires_in: field_seconds(&data, "expires_in"),
        interval: field_seconds(&data, "interval"),
    })
}

/// `_print_device_code_instructions` without opening a browser.
pub fn print_instructions(out: &mut dyn Write, url: &str, code: &str) {
    let _ = writeln!(out);
    let _ = writeln!(out, "To continue:");
    let _ = writeln!(out, "  1. Open: {url}");
    let _ = writeln!(out, "  2. If prompted, enter code: {code}");
}

/// `device_flow_error`: plain copy per RFC 8628 error code, with the raw code on a Details line.
pub fn device_flow_error(code: &str, description: &str) -> AuthError {
    let lead = match code {
        "expired_token" => format!(
            "The sign-in code expired before it was approved in the browser. Run `{RETRY_COMMAND}` to get a new code."
        ),
        "access_denied" => format!(
            "Sign-in was declined in the browser. Run `{RETRY_COMMAND}` to try again, or `hermes model` to pick a different provider."
        ),
        "invalid_grant" => format!(
            "The sign-in code was not accepted by the server. Run `{RETRY_COMMAND}` to get a new code."
        ),
        "invalid_client" => format!(
            "The server did not recognize this copy of Hermes. Run `hermes update`, then `{RETRY_COMMAND}` again."
        ),
        _ => format!(
            "Sign-in did not complete: {}. Run `{RETRY_COMMAND}` to try again.",
            if description.is_empty() {
                "the server rejected the request"
            } else {
                description
            }
        ),
    };
    let details = if code.is_empty() {
        description.to_owned()
    } else {
        format!("{code}: {description}")
    };
    AuthError {
        message: if details.is_empty() {
            lead
        } else {
            format!("{lead}\n  Details: {details}")
        },
        code: (!code.is_empty()).then(|| code.to_owned()),
        terminal: false,
    }
}

/// `_nous_device_auth_timeout_message`.
pub fn timeout_message(portal: &str) -> String {
    format!(
        "Timed out waiting for device authorization.\n  Portal sign-in is required before the device code can be approved.\n  If the browser showed a CAPTCHA / 'You did not pass CAPTCHA' error,\n  finish signing in at the Portal in a normal browser tab, then retry:\n    hermes portal\n  Portal login: {}/login",
        portal.trim_end_matches('/')
    )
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

async fn sleep_until_deadline(seconds: u64, deadline: Instant) {
    let wake = Instant::now() + Duration::from_secs(seconds);
    tokio::time::sleep_until(wake.min(deadline)).await;
}

/// `_poll_for_token` over `_poll_device_token_generic`.
pub async fn poll_for_token(
    client: &reqwest::Client,
    portal: &str,
    client_id: &str,
    device: &DeviceCode,
) -> Result<Map<String, Value>, AuthError> {
    let deadline = Instant::now() + Duration::from_secs(device.expires_in.max(1));
    let mut interval = device
        .interval
        .clamp(1, DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS.max(1));
    let mut edge_backoff: u64 = 0;
    while Instant::now() < deadline {
        let response = client
            .post(format!("{portal}/api/oauth/token"))
            .form(&[
                ("grant_type", DEVICE_CODE_GRANT_TYPE),
                ("client_id", client_id),
                ("device_code", device.device_code.as_str()),
            ])
            .send()
            .await
            .map_err(|error| transport(&error))?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(|error| transport(&error))?;
        if status == 200 {
            let payload: Value = serde_json::from_slice(&body)
                .map_err(|_| AuthError::new("Token endpoint returned invalid JSON"))?;
            let Value::Object(payload) = payload else {
                return Err(AuthError::new("Token endpoint returned invalid JSON"));
            };
            if !payload.contains_key("access_token") {
                return Err(AuthError::new(
                    "Token response did not include access_token",
                ));
            }
            return Ok(payload);
        }
        let Ok(Value::Object(error)) = serde_json::from_slice::<Value>(&body) else {
            let mitigated = status == 403 && headers.contains_key("x-vercel-mitigated");
            if matches!(status, 408 | 429) || status >= 500 || mitigated {
                edge_backoff = match retry_after(&headers) {
                    Some(wait) => wait.max(interval).min(60),
                    None => (edge_backoff * 2).max(interval * 2).clamp(5, 60),
                };
                sleep_until_deadline(edge_backoff, deadline).await;
                continue;
            }
            if status >= 400 {
                return Err(AuthError::new(format!(
                    "Token endpoint returned HTTP {status}"
                )));
            }
            return Err(AuthError::new(
                "Token endpoint returned a non-JSON error response",
            ));
        };
        edge_backoff = 0;
        let code = error.get("error").and_then(Value::as_str).unwrap_or("");
        match code {
            "authorization_pending" => sleep_until_deadline(interval, deadline).await,
            "slow_down" => {
                interval = (interval + 1).min(30);
                sleep_until_deadline(interval, deadline).await;
            }
            _ => {
                let description = error
                    .get("error_description")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("Unknown authentication error");
                return Err(device_flow_error(code, description));
            }
        }
    }
    Err(AuthError {
        code: Some("device_code_timeout".to_owned()),
        ..AuthError::new(timeout_message(portal))
    })
}

/// `_refresh_access_token`: POST the refresh grant with the token in `x-nous-refresh-token`.
pub async fn refresh_access_token(
    client: &reqwest::Client,
    portal: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Map<String, Value>, AuthError> {
    let response = client
        .post(format!("{portal}/api/oauth/token"))
        .header("x-nous-refresh-token", refresh_token)
        .form(&[("grant_type", "refresh_token"), ("client_id", client_id)])
        .send()
        .await
        .map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    let mitigated = response
        .headers()
        .get("x-vercel-mitigated")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.bytes().await.map_err(|error| transport(&error))?;
    if status == 200 {
        let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
            return Err(AuthError::new("Refresh response was not JSON"));
        };
        if !payload.contains_key("access_token") {
            return Err(AuthError {
                code: Some("invalid_token".to_owned()),
                terminal: true,
                ..AuthError::new("Refresh response missing access_token")
            });
        }
        return Ok(payload);
    }
    if (500..=599).contains(&status) {
        return Err(AuthError::new(format!(
            "Nous Portal is temporarily unavailable (HTTP {status})."
        )));
    }
    if let Some(mitigated) = mitigated.filter(|_| matches!(status, 403 | 429)) {
        return Err(AuthError::new(format!(
            "Nous Portal's edge firewall challenged the token refresh (HTTP {status}, x-vercel-mitigated={mitigated}). Credentials kept; try again shortly."
        )));
    }
    let payload = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    let code = payload
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| matches!(status, 401 | 403).then(|| "invalid_grant".to_owned()));
    let description = payload
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let terminal = code.as_deref().is_some_and(|code| {
        matches!(
            code,
            "invalid_grant" | "invalid_token" | "refresh_token_reused" | "unauthorized_client"
        )
    });
    let message = match (&code, description.is_empty()) {
        (Some(code), false) => format!("Nous token refresh failed ({code}): {description}"),
        (Some(code), true) => format!("Nous token refresh failed ({code}) (HTTP {status})."),
        (None, _) => format!("Nous token refresh failed (HTTP {status})."),
    };
    Err(AuthError {
        message,
        code,
        terminal,
    })
}

fn iso_after(now: chrono::DateTime<chrono::Utc>, seconds: u64) -> String {
    let seconds = i64::try_from(seconds).unwrap_or(i64::MAX / 2);
    (now + chrono::TimeDelta::seconds(seconds)).to_rfc3339()
}

/// A portal-supplied inference URL is used only when it is an absolute https URL.
fn usable_inference_url(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(text).ok()?;
    (url.scheme() == "https" && url.host_str().is_some()).then(|| text.to_owned())
}

/// Copy a token response into `credential` (`_apply_nous_refreshed_tokens`): the new pair, its
/// expiry, and the portal's inference URL when it names one. The status is cleared.
pub fn apply_tokens(credential: &mut Credential, tokens: &Map<String, Value>) {
    let now = chrono::Utc::now();
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(refresh) = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    {
        credential.refresh_token = Some(refresh.to_owned());
    }
    let expires_in = field_seconds(&Value::Object(tokens.clone()), "expires_in");
    credential.expires_at = Some(iso_after(now, expires_in));
    credential.last_refresh = Some(now.to_rfc3339());
    credential.agent_key = Some(access.clone());
    credential.access_token = access;
    if let Some(url) = usable_inference_url(tokens.get("inference_base_url")) {
        credential.inference_base_url = Some(url);
    }
    for key in ["token_type", "scope"] {
        if let Some(value) = tokens.get(key).filter(|value| !value.is_null()) {
            credential.extra.insert(key.to_owned(), value.clone());
        }
    }
    credential
        .extra
        .insert("obtained_at".to_owned(), Value::String(now.to_rfc3339()));
    credential
        .extra
        .insert("expires_in".to_owned(), Value::from(expires_in));
    credential.last_status = None;
    credential.last_status_at = None;
    credential.last_error_code = None;
    credential.last_error_reason = None;
    credential.last_error_message = None;
    credential.last_error_reset_at = None;
}

/// `hermes auth add nous --type oauth`: run the device flow and build the pool entry.
pub async fn nous_device_login(
    portal: &str,
    inference: &str,
    label: Option<String>,
    position: usize,
    out: &mut dyn Write,
) -> Result<Credential, AuthError> {
    nous_device_login_with(
        portal,
        inference,
        label,
        position,
        out,
        LoginOptions::default(),
    )
    .await
}

/// [`nous_device_login`] with a request timeout and optional browser launch.
pub async fn nous_device_login_with(
    portal: &str,
    inference: &str,
    label: Option<String>,
    position: usize,
    out: &mut dyn Write,
    options: LoginOptions,
) -> Result<Credential, AuthError> {
    let portal = portal.trim_end_matches('/');
    let client = http_client_with(options.timeout_seconds)?;
    let _ = writeln!(out, "Starting Hermes login via Nous Portal...");
    let _ = writeln!(out, "Portal: {portal}");
    let device = request_device_code(
        &client,
        portal,
        DEFAULT_NOUS_CLIENT_ID,
        Some(DEFAULT_NOUS_SCOPE),
    )
    .await?;
    print_instructions(out, &device.verification_uri_complete, &device.user_code);
    if options.open_browser && open_browser(&device.verification_uri_complete) {
        let _ = writeln!(out, "  (Browser opened automatically)");
    }
    let interval = device
        .interval
        .clamp(1, DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS.max(1));
    let _ = writeln!(out, "Waiting for approval (polling every {interval}s)...");
    let _ = out.flush();
    let tokens = poll_for_token(&client, portal, DEFAULT_NOUS_CLIENT_ID, &device).await?;
    let label = label
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| format!("nous-oauth-{position}"));
    let mut credential = Credential::api_key(label, String::new(), None);
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = NOUS_DEVICE_CODE_SOURCE.to_owned();
    credential.inference_base_url = Some(inference.trim_end_matches('/').to_owned());
    credential.base_url = credential.inference_base_url.clone();
    credential.extra.insert(
        "portal_base_url".to_owned(),
        Value::String(portal.to_owned()),
    );
    credential.extra.insert(
        "client_id".to_owned(),
        Value::String(DEFAULT_NOUS_CLIENT_ID.to_owned()),
    );
    credential.extra.insert(
        "scope".to_owned(),
        Value::String(DEFAULT_NOUS_SCOPE.to_owned()),
    );
    credential
        .extra
        .insert("token_type".to_owned(), Value::String("Bearer".to_owned()));
    apply_tokens(&mut credential, &tokens);
    if credential.inference_base_url.as_deref() != Some(inference.trim_end_matches('/'))
        && let Some(url) = &credential.inference_base_url
    {
        let _ = writeln!(out, "Using portal-provided inference URL: {url}");
    }
    credential.base_url = credential.inference_base_url.clone();
    Ok(credential)
}

/// The portal an OAuth entry refreshes against, when it can be refreshed at all.
pub fn refresh_portal(credential: &Credential) -> Option<String> {
    if credential.auth_type != AUTH_TYPE_OAUTH
        || credential
            .refresh_token
            .as_deref()
            .is_none_or(|token| token.trim().is_empty())
    {
        return None;
    }
    credential
        .extra
        .get("portal_base_url")
        .and_then(Value::as_str)
        .map(|portal| portal.trim_end_matches('/').to_owned())
}

/// Whether `credential` can be renewed: a portal grant, a Hermes-minted Anthropic PKCE
/// login, an OpenAI Codex, xAI, Qwen or MiniMax OAuth grant.
pub fn can_refresh(credential: &Credential) -> bool {
    refresh_portal(credential).is_some()
        || anthropic::is_pkce_credential(credential)
        || codex::is_codex_credential(credential)
        || xai::is_xai_credential(credential)
        || minimax::is_minimax_credential(credential)
        || qwen::is_qwen_credential(credential)
}

/// Whether the access token expires within the refresh skew.
pub fn is_expiring(credential: &Credential, now: f64) -> bool {
    if codex::is_codex_credential(credential) && credential.expires_at.is_none() {
        return codex::is_expiring(&credential.access_token, ACCESS_TOKEN_REFRESH_SKEW_SECONDS);
    }
    if xai::is_xai_credential(credential) {
        let skew = xai::proactive_refresh_skew(&credential.access_token, now);
        if xai::jwt_exp(&credential.access_token).is_some() {
            return xai::is_expiring_with_skew(&credential.access_token, skew, now);
        }
    }
    let skew = if minimax::is_minimax_credential(credential) {
        minimax::REFRESH_SKEW_SECONDS
    } else {
        ACCESS_TOKEN_REFRESH_SKEW_SECONDS
    };
    credential
        .expires_at
        .as_ref()
        .and_then(|at| crate::pool::parse_timestamp(&Value::String(at.clone())))
        .is_some_and(|at| at - now <= skew)
}

/// Refresh `credential` against its portal, returning the updated entry.
pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    if anthropic::is_pkce_credential(credential) {
        return anthropic::refresh_credential(credential).await;
    }
    if codex::is_codex_credential(credential) {
        return codex::refresh_credential(credential).await;
    }
    if xai::is_xai_credential(credential) {
        return xai::refresh_credential(credential).await;
    }
    if minimax::is_minimax_credential(credential) {
        return minimax::refresh_credential(credential).await;
    }
    if qwen::is_qwen_credential(credential) {
        return qwen::refresh_credential(credential).await;
    }
    let portal = refresh_portal(credential)
        .ok_or_else(|| AuthError::new("This credential cannot be refreshed."))?;
    let client_id = credential
        .extra
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_NOUS_CLIENT_ID)
        .to_owned();
    let client = http_client()?;
    let tokens = refresh_access_token(
        &client,
        &portal,
        &client_id,
        credential.refresh_token.as_deref().unwrap_or_default(),
    )
    .await?;
    let mut updated = credential.clone();
    apply_tokens(&mut updated, &tokens);
    Ok(updated)
}

#[cfg(test)]
mod tests;
