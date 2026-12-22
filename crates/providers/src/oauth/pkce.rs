//! Generic OAuth 2.0 authorization-code + PKCE loopback login, as upstream
//! `hermes_cli/auth_oauth_pkce_plugin.py`.
//!
//! The listener binds the literal loopback host, validates the callback `state` in constant time,
//! exchanges the code at a validated token endpoint and returns persistable token fields. All
//! endpoints are explicit, so tests can point them at a loopback mock IdP.

use std::io::Write;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::AuthError;

fn error(code: &str, message: impl Into<String>, terminal: bool) -> AuthError {
    AuthError {
        message: message.into(),
        code: Some(code.to_owned()),
        terminal,
    }
}

/// Public-client OAuth metadata for one provider (no client secret; PKCE is the proof).
#[derive(Clone, Debug)]
pub struct PkceConfig {
    pub provider: String,
    pub client_id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub scopes: Vec<String>,
    pub redirect_port: u16,
    pub redirect_path: String,
    pub timeout_seconds: f64,
    pub extra_authorize_params: Vec<(String, String)>,
}

impl PkceConfig {
    pub fn new(
        provider: impl Into<String>,
        client_id: impl Into<String>,
        authorize_url: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            client_id: client_id.into(),
            authorize_url: authorize_url.into(),
            token_url: token_url.into(),
            scopes: Vec::new(),
            redirect_port: 0,
            redirect_path: "/callback".to_owned(),
            timeout_seconds: 600.0,
            extra_authorize_params: Vec::new(),
        }
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn endpoint_host(url: &str, name: &str, provider: &str) -> Result<String, AuthError> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| {
        error(
            "oauth_endpoint_invalid",
            format!("{provider}: OAuth {name} is not a valid URL."),
            false,
        )
    })?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() {
        return Err(error(
            "oauth_endpoint_invalid",
            format!("{provider}: OAuth {name} has no host."),
            false,
        ));
    }
    let https = parsed.scheme() == "https";
    let loopback = parsed.scheme() == "http" && is_loopback_host(&host);
    if !https && !loopback {
        return Err(error(
            "oauth_endpoint_invalid",
            format!("{provider}: OAuth {name} must use HTTPS."),
            false,
        ));
    }
    Ok(host)
}

/// Refuse a misdeclared config before any network request (login and refresh both call this).
pub fn validate_config(cfg: &PkceConfig) -> Result<(), AuthError> {
    if cfg.client_id.trim().is_empty() {
        return Err(error(
            "oauth_client_id_missing",
            format!("{}: OAuth client_id is missing.", cfg.provider),
            false,
        ));
    }
    let authorize_host = endpoint_host(&cfg.authorize_url, "authorize_url", &cfg.provider)?;
    let token_host = endpoint_host(&cfg.token_url, "token_url", &cfg.provider)?;
    let allowed =
        token_host == authorize_host || token_host.ends_with(&format!(".{authorize_host}"));
    if !allowed {
        return Err(error(
            "oauth_token_host_rejected",
            format!(
                "{}: OAuth token_url host {token_host:?} is not on the allowlist [{authorize_host:?}].",
                cfg.provider
            ),
            false,
        ));
    }
    if cfg.redirect_path.is_empty() || !cfg.redirect_path.starts_with('/') {
        return Err(error(
            "oauth_redirect_invalid",
            format!("{}: OAuth redirect_path must start with '/'.", cfg.provider),
            false,
        ));
    }
    Ok(())
}

/// Parsed callback query parameters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Callback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// Parse and validate a pasted callback URL or bare query (`?code=...&state=...`).
pub fn parse_callback_url(
    raw: &str,
    expected_state: Option<&str>,
) -> Result<Option<Callback>, AuthError> {
    let cleaned = raw.trim().trim_matches(['"', '\'', '<', '>']);
    if cleaned.is_empty() {
        return Ok(None);
    }
    let url = if cleaned.starts_with('?') {
        reqwest::Url::parse(&format!("http://localhost/{cleaned}")).ok()
    } else if cleaned.contains("://") {
        reqwest::Url::parse(cleaned).ok()
    } else {
        None
    };
    let Some(url) = url else {
        return Ok(None);
    };
    let mut callback = Callback::default();
    for (key, value) in url.query_pairs() {
        let value = value.into_owned();
        match key.as_ref() {
            "code" => callback.code = Some(value),
            "state" => callback.state = Some(value),
            "error" => callback.error = Some(value),
            "error_description" => callback.error_description = Some(value),
            _ => {}
        }
    }
    if callback.code.is_none() && callback.error.is_none() {
        if cleaned.contains("://") || cleaned.contains('?') {
            return Err(error(
                "oauth_invalid_callback_url",
                "Callback URL must include ?code=...&state=... (or an ?error=... from the provider).",
                false,
            ));
        }
        return Ok(None);
    }
    validate_callback(&callback, expected_state)?;
    Ok(Some(callback))
}

/// Validate `state` first, then `error`, then `code`.
pub fn validate_callback(
    callback: &Callback,
    expected_state: Option<&str>,
) -> Result<(), AuthError> {
    if let Some(expected) = expected_state {
        let returned = callback.state.as_deref().unwrap_or("");
        let matches = constant_time_eq(returned.as_bytes(), expected.as_bytes());
        if !matches {
            return Err(error(
                "oauth_state_mismatch",
                "Authorization callback state mismatch — the redirect did not come from this login.",
                false,
            ));
        }
    }
    if let Some(err) = &callback.error {
        let detail = callback
            .error_description
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or(err);
        return Err(error(
            "oauth_authorization_denied",
            format!("authorization failed: {detail}"),
            false,
        ));
    }
    if callback
        .code
        .as_deref()
        .is_none_or(|code| code.trim().is_empty())
    {
        return Err(error(
            "oauth_no_code",
            "callback carried no authorization code.",
            false,
        ));
    }
    Ok(())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    getrandom::fill(&mut bytes).expect("operating system randomness");
    bytes
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((value >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Generate a PKCE `(verifier, S256 challenge)`.
pub fn generate_pkce() -> (String, String) {
    let verifier = base64url(&random_bytes(32));
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// Build the provider authorize URL.
pub fn authorize_url(cfg: &PkceConfig, redirect_uri: &str, state: &str, challenge: &str) -> String {
    let mut url = reqwest::Url::parse(&cfg.authorize_url).expect("validated authorize URL");
    {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in &cfg.extra_authorize_params {
            pairs.append_pair(key, value);
        }
        pairs.append_pair("client_id", &cfg.client_id);
        pairs.append_pair("response_type", "code");
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("state", state);
        pairs.append_pair("code_challenge", challenge);
        pairs.append_pair("code_challenge_method", "S256");
        if !cfg.scopes.is_empty() {
            pairs.append_pair("scope", &cfg.scopes.join(" "));
        }
    }
    url.into()
}

/// Token fields returned by the token endpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct PkceTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub last_refresh: String,
}

fn token_fields(payload: &Value, fallback_refresh: Option<&str>) -> Result<PkceTokens, AuthError> {
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            error(
                "oauth_token_exchange_failed",
                "OAuth token response carried no access_token.",
                false,
            )
        })?;
    let refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .or_else(|| fallback_refresh.map(str::to_owned));
    let ttl = payload
        .get("expires_in")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0);
    Ok(PkceTokens {
        access_token: access.to_owned(),
        refresh_token: refresh,
        expires_at_ms: (ttl > 0.0)
            .then(|| chrono::Utc::now().timestamp_millis() + (ttl * 1000.0) as i64),
        last_refresh: chrono::Utc::now().to_rfc3339(),
    })
}

fn post_token(
    client: &reqwest::Client,
    cfg: &PkceConfig,
    form: &[(&str, &str)],
    fallback_refresh: Option<&str>,
) -> impl std::future::Future<Output = Result<PkceTokens, AuthError>> {
    let url = cfg.token_url.clone();
    let form: Vec<(String, String)> = form
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let client = client.clone();
    async move {
        let pairs: Vec<(&str, &str)> = form
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let response = client
            .post(&url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&pairs)
            .send()
            .await
            .map_err(|_| {
                error(
                    "oauth_token_request_failed",
                    "OAuth token request failed.",
                    false,
                )
            })?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status >= 400 {
            let provider_error = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let terminal = matches!(
                provider_error.as_str(),
                "invalid_grant" | "invalid_token" | "refresh_token_reused"
            );
            let suffix = if provider_error.is_empty() {
                String::new()
            } else {
                format!(" ({provider_error})")
            };
            return Err(error(
                if provider_error.is_empty() {
                    "oauth_token_exchange_failed"
                } else {
                    &provider_error
                },
                format!("OAuth token request failed with HTTP {status}{suffix}."),
                terminal,
            ));
        }
        token_fields(&payload, fallback_refresh)
    }
}

/// Exchange an authorization code for tokens.
pub async fn exchange_code(
    cfg: &PkceConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<PkceTokens, AuthError> {
    validate_config(cfg)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            error(
                "oauth_token_request_failed",
                "OAuth token request failed.",
                false,
            )
        })?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
        ("client_id", cfg.client_id.as_str()),
    ];
    post_token(&client, cfg, &form, None).await
}

/// Refresh using an authorization-code PKCE grant's refresh token.
pub async fn refresh_tokens(
    cfg: &PkceConfig,
    refresh_token: &str,
) -> Result<PkceTokens, AuthError> {
    validate_config(cfg)?;
    if refresh_token.trim().is_empty() {
        return Err(error(
            "oauth_missing_refresh_token",
            format!(
                "{}: OAuth refresh_token is missing; re-authenticate.",
                cfg.provider
            ),
            true,
        ));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            error(
                "oauth_token_request_failed",
                "OAuth token request failed.",
                false,
            )
        })?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", cfg.client_id.as_str()),
    ];
    post_token(&client, cfg, &form, Some(refresh_token)).await
}

/// Run the loopback authorization-code + PKCE login. `cfg.redirect_port == 0` binds an
/// ephemeral port.
pub async fn loopback_login(
    cfg: &PkceConfig,
    open_browser: bool,
    out: &mut dyn Write,
) -> Result<PkceTokens, AuthError> {
    validate_config(cfg)?;
    let host = reqwest::Url::parse(&cfg.authorize_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host == "localhost" && cfg.token_url.starts_with("http://127.0.0.1") {
        // Both loopback: validation already accepted the shared loopback host family.
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", cfg.redirect_port))
        .await
        .map_err(|bind_error| {
            error(
                "oauth_callback_bind_failed",
                format!(
                    "{}: Could not bind callback server on 127.0.0.1:{}: {bind_error}",
                    cfg.provider, cfg.redirect_port
                ),
                false,
            )
        })?;
    let port = listener
        .local_addr()
        .map_err(|local_error| error("oauth_callback_bind_failed", local_error.to_string(), false))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{}", cfg.redirect_path);
    let (verifier, challenge) = generate_pkce();
    let state = base64url(&random_bytes(32));
    let auth_url = authorize_url(cfg, &redirect_uri, &state, &challenge);
    let _ = writeln!(
        out,
        "Open this URL to authorize {}:\n  {auth_url}\n",
        cfg.provider
    );
    let _ = writeln!(
        out,
        "Waiting for the {} callback on {} (timeout {}s)...",
        cfg.provider, redirect_uri, cfg.timeout_seconds as u64
    );
    let _ = out.flush();
    if open_browser {
        let _ = super::open_browser(&auth_url);
    }
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs_f64(cfg.timeout_seconds.max(0.05));
    let code = loop {
        let accepted = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| {
                error(
                    "oauth_callback_timeout",
                    format!(
                        "{}: Authorization timed out waiting for the local callback.",
                        cfg.provider
                    ),
                    false,
                )
            })?
            .map_err(|accept_error| {
                error("oauth_callback_failed", accept_error.to_string(), false)
            })?;
        let (mut socket, _) = accepted;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
        let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{target}")).ok();
        let path = parsed.as_ref().map(reqwest::Url::path).unwrap_or("");
        let reply = if path == cfg.redirect_path {
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 57\r\nConnection: close\r\n\r\n<html><body><h1>Authorization received.</h1></body></html>"
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        };
        let _ = socket.write_all(reply.as_bytes()).await;
        let _ = socket.shutdown().await;
        if path != cfg.redirect_path {
            continue;
        }
        let callback = parse_callback_url(target, Some(&state))?.unwrap_or_default();
        validate_callback(&callback, Some(&state))?;
        break callback.code.unwrap_or_default();
    };
    exchange_code(cfg, &code, &redirect_uri, &verifier).await
}

/// Parse a `refresh_token`/`access_token` pair straight out of a token payload (test/helper).
pub fn tokens_from_payload(
    payload: &Value,
    fallback_refresh: Option<&str>,
) -> Result<PkceTokens, AuthError> {
    token_fields(payload, fallback_refresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Form;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;

    #[test]
    fn config_validation_pins_https_and_token_host() {
        let mut cfg = PkceConfig::new(
            "demo",
            "client-1",
            "https://idp.example/authorize",
            "https://idp.example/token",
        );
        assert!(validate_config(&cfg).is_ok());
        cfg.token_url = "https://sub.idp.example/token".into();
        assert!(validate_config(&cfg).is_ok());
        cfg.token_url = "https://evil.example/token".into();
        let error = validate_config(&cfg).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("oauth_token_host_rejected"));
        cfg.token_url = "http://idp.example/token".into();
        assert_eq!(
            validate_config(&cfg).unwrap_err().code.as_deref(),
            Some("oauth_endpoint_invalid")
        );
        cfg.authorize_url = "http://127.0.0.1:9/authorize".into();
        cfg.token_url = "http://127.0.0.1:9/token".into();
        assert!(validate_config(&cfg).is_ok());
        cfg.client_id.clear();
        assert_eq!(
            validate_config(&cfg).unwrap_err().code.as_deref(),
            Some("oauth_client_id_missing")
        );
    }

    #[test]
    fn callback_parser_validates_state_error_and_code() {
        let callback = parse_callback_url("?code=abc&state=s1", Some("s1"))
            .unwrap()
            .unwrap();
        assert_eq!(callback.code.as_deref(), Some("abc"));
        let mismatch = parse_callback_url("?code=abc&state=wrong", Some("s1")).unwrap_err();
        assert_eq!(mismatch.code.as_deref(), Some("oauth_state_mismatch"));
        let denied = parse_callback_url(
            "http://localhost/cb?error=access_denied&state=s1&error_description=no",
            Some("s1"),
        )
        .unwrap_err();
        assert_eq!(denied.code.as_deref(), Some("oauth_authorization_denied"));
        assert!(denied.message.contains("no"));
        let missing = parse_callback_url("http://localhost/cb?state=s1", Some("s1")).unwrap_err();
        assert_eq!(missing.code.as_deref(), Some("oauth_invalid_callback_url"));
        assert!(parse_callback_url("", None).unwrap().is_none());
        assert!(parse_callback_url("bare-code", None).unwrap().is_none());
    }

    #[test]
    fn pkce_challenge_is_s256_base64url_and_url_carries_params() {
        let (verifier, challenge) = generate_pkce();
        assert!(verifier.len() >= 43 && challenge.len() == 43);
        assert!(!challenge.contains('=') && !challenge.contains('+'));
        let mut cfg = PkceConfig::new(
            "demo",
            "client-1",
            "https://idp.example/authorize?x=1",
            "https://idp.example/token",
        );
        cfg.scopes = vec!["openid".into(), "email".into()];
        let url = authorize_url(&cfg, "http://127.0.0.1:9/cb", "state", &challenge);
        let parsed = reqwest::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs["client_id"], "client-1");
        assert_eq!(pairs["response_type"], "code");
        assert_eq!(pairs["code_challenge"], challenge);
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["scope"], "openid email");
        assert_eq!(pairs["x"], "1");
    }

    #[tokio::test]
    async fn exchange_and_refresh_round_trip_over_loopback() {
        let app = Router::new().route(
            "/token",
            post(|Form(form): Form<Vec<(String, String)>>| async move {
                let field = |name: &str| {
                    form.iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default()
                };
                match field("grant_type").as_str() {
                    "authorization_code" => {
                        assert_eq!(field("code"), "code-1");
                        assert_eq!(field("code_verifier"), "verifier");
                        assert_eq!(field("client_id"), "client-1");
                        Json(json!({
                            "access_token": "at-1",
                            "refresh_token": "rt-1",
                            "expires_in": 3600
                        }))
                    }
                    "refresh_token" => {
                        assert_eq!(field("refresh_token"), "rt-1");
                        Json(json!({
                            "access_token": "at-2",
                            "refresh_token": "rt-2",
                            "expires_in": "1800"
                        }))
                    }
                    other => panic!("unexpected grant {other}"),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = PkceConfig::new(
            "demo",
            "client-1",
            format!("http://{address}/authorize"),
            format!("http://{address}/token"),
        );
        let tokens = exchange_code(&cfg, "code-1", "http://127.0.0.1:9/cb", "verifier")
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "at-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
        assert!(tokens.expires_at_ms.is_some());
        let refreshed = refresh_tokens(&cfg, "rt-1").await.unwrap();
        assert_eq!(refreshed.access_token, "at-2");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt-2"));
    }
}
