//! OpenRouter OAuth PKCE login (`hermes_cli/auth_openrouter.py`).
//!
//! OpenRouter's `POST /auth/keys` exchanges a browser-issued code for a plain user-controlled
//! API key (no refresh token). The browser returns `?code=` without `state`, so the CSRF nonce
//! rides in the loopback callback path; any other path is a 404 and never reaches the exchange.

use std::io::Write;
use std::time::Duration;

use serde_json::{Value, json};

use super::AuthError;

pub const AUTH_URL: &str = "https://openrouter.ai/auth";
pub const AUTH_KEYS_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
pub const OAUTH_DOCS_URL: &str = "https://openrouter.ai/docs/guides/overview/auth/oauth";
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const POOL_SOURCE: &str = "manual:openrouter_pkce";

fn failure(code: &str, message: impl Into<String>, terminal: bool) -> AuthError {
    AuthError {
        message: message.into(),
        code: Some(code.to_owned()),
        terminal,
    }
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

pub fn auth_url() -> String {
    env_first(&["HERMES_OPENROUTER_OAUTH_AUTH_URL"]).unwrap_or_else(|| AUTH_URL.to_owned())
}

pub fn keys_url() -> String {
    env_first(&[
        "HERMES_OPENROUTER_OAUTH_KEYS_URL",
        "HERMES_OPENROUTER_OAUTH_TOKEN_URL",
    ])
    .unwrap_or_else(|| AUTH_KEYS_URL.to_owned())
}

pub fn base_url() -> String {
    env_first(&["OPENROUTER_BASE_URL"]).unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

fn random_nonce() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("operating system randomness");
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for byte in bytes {
        out.push(ALPHABET[(byte & 63) as usize] as char);
    }
    out
}

/// Exchange an authorization code for an OpenRouter API key. The key never enters a log or error.
pub async fn exchange_code_with(
    url: &str,
    code: &str,
    code_verifier: &str,
    timeout_seconds: f64,
) -> Result<String, AuthError> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        20.0
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .build()
        .map_err(|error| {
            failure(
                "openrouter_token_exchange_failed",
                format!("OpenRouter code exchange failed: {error}"),
                false,
            )
        })?;
    let response = client
        .post(url)
        .json(&json!({
            "code": code,
            "code_verifier": code_verifier,
            "code_challenge_method": "S256",
        }))
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|error| {
            failure(
                "openrouter_token_exchange_failed",
                format!("OpenRouter code exchange failed: {error}"),
                false,
            )
        })?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status == 403 {
        return Err(failure(
            "openrouter_token_exchange_denied",
            "OpenRouter rejected the authorization code (invalid, already used, or older than 10 minutes). Run the login again.",
            true,
        ));
    }
    if status >= 400 {
        let detail: String = body.trim().chars().take(2048).collect();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" Response: {detail}")
        };
        return Err(failure(
            "openrouter_token_exchange_failed",
            format!("OpenRouter code exchange failed (HTTP {status}).{suffix}"),
            false,
        ));
    }
    let payload: Value = serde_json::from_str(&body).map_err(|_| {
        failure(
            "openrouter_token_exchange_invalid",
            "OpenRouter code exchange returned a non-JSON body.",
            false,
        )
    })?;
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            failure(
                "openrouter_token_exchange_invalid",
                "OpenRouter code exchange response did not include a 'key'.",
                false,
            )
        })?;
    Ok(key.to_owned())
}

/// Run the browser Authorization-Code + PKCE flow over a loopback listener.
pub async fn login_with(
    open_browser: bool,
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<String, AuthError> {
    let timeout = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        300.0
    };
    let (verifier, challenge) = super::pkce::generate_pkce();
    let nonce = random_nonce();
    let path = format!("/callback/{nonce}");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| {
            failure(
                "openrouter_callback_bind_failed",
                format!("OpenRouter callback server could not bind 127.0.0.1: {error}"),
                false,
            )
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| failure("openrouter_callback_bind_failed", error.to_string(), false))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{path}");
    let mut authorize = reqwest::Url::parse(&auth_url()).map_err(|_| {
        failure(
            "openrouter_auth_url_invalid",
            "OpenRouter authorize URL is not valid.",
            false,
        )
    })?;
    authorize
        .query_pairs_mut()
        .append_pair("callback_url", &redirect_uri)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    let auth = authorize.to_string();
    let _ = writeln!(
        out,
        "Open this URL to authorize Hermes with OpenRouter:\n  {auth}\n\nDocs: {OAUTH_DOCS_URL}"
    );
    let _ = writeln!(out, "Waiting for the OpenRouter callback...");
    let _ = out.flush();
    if open_browser {
        let _ = super::open_browser(&auth);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout.max(0.05));
    let code = loop {
        let (mut socket, _) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| {
                failure(
                    "openrouter_callback_timeout",
                    "Timed out waiting for the OpenRouter callback.",
                    false,
                )
            })?
            .map_err(|error| {
                failure(
                    "openrouter_callback_failed",
                    format!("OpenRouter callback failed: {error}"),
                    false,
                )
            })?;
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
        let request_path = parsed.as_ref().map(reqwest::Url::path).unwrap_or("");
        let reply = if request_path == path {
            let body = "<html><body><h1>Authorization received. You may close this window.</h1></body></html>";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        };
        let _ = socket.write_all(reply.as_bytes()).await;
        let _ = socket.shutdown().await;
        if request_path != path {
            continue;
        }
        let Some(parsed) = parsed else {
            return Err(failure(
                "openrouter_auth_no_code",
                "OpenRouter callback URL was invalid.",
                false,
            ));
        };
        let mut code = None;
        let mut error = None;
        let mut description = None;
        for (name, value) in parsed.query_pairs() {
            match name.as_ref() {
                "code" => code = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                "error_description" => description = Some(value.into_owned()),
                _ => {}
            }
        }
        if let Some(error) = error {
            let detail = description
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| error.clone());
            return Err(failure(
                "openrouter_auth_denied",
                format!("OpenRouter authorization failed: {detail}"),
                false,
            ));
        }
        break code
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                failure(
                    "openrouter_auth_no_code",
                    "OpenRouter callback did not carry an authorization code.",
                    false,
                )
            })?;
    };
    let _ = writeln!(
        out,
        "Exchanging the authorization code for an OpenRouter API key..."
    );
    let _ = out.flush();
    exchange_code_with(&keys_url(), &code, &verifier, 20.0).await
}

/// Run the login against configured endpoints.
pub async fn login(
    open_browser: bool,
    timeout_seconds: f64,
    out: &mut dyn Write,
) -> Result<String, AuthError> {
    login_with(open_browser, timeout_seconds, out).await
}

/// Build the pool entry `auth add openrouter --type oauth` mints.
pub fn pool_credential(api_key: &str, label: String) -> crate::pool::Credential {
    let mut credential = crate::pool::Credential::api_key(
        label,
        api_key.to_owned(),
        Some(base_url().trim_end_matches('/').to_owned()),
    );
    credential.source = POOL_SOURCE.to_owned();
    credential.extra.insert(
        "provider".to_owned(),
        Value::String("openrouter".to_owned()),
    );
    credential
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::routing::post;
    use axum::{Json, Router};

    #[tokio::test]
    async fn exchange_posts_json_and_returns_the_key() {
        let app = Router::new().route(
            "/keys",
            post(|body: Bytes| async move {
                let payload: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(payload["code"], "oc-1");
                assert_eq!(payload["code_verifier"], "verifier");
                assert_eq!(payload["code_challenge_method"], "S256");
                Json(json!({"key": "sk-or-v1-test"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = exchange_code_with(&format!("http://{address}/keys"), "oc-1", "verifier", 2.0)
            .await
            .unwrap();
        assert_eq!(key, "sk-or-v1-test");
        let credential = pool_credential(&key, "acct".into());
        assert_eq!(credential.auth_type, "api_key");
        assert_eq!(credential.source, POOL_SOURCE);
        assert_eq!(credential.access_token, "sk-or-v1-test");
    }

    #[tokio::test]
    async fn exchange_maps_denied_and_invalid_bodies() {
        let app = Router::new()
            .route(
                "/denied",
                post(|| async { (axum::http::StatusCode::FORBIDDEN, "no") }),
            )
            .route("/bad", post(|| async { Json(json!({"nope": true})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let denied = exchange_code_with(&format!("http://{address}/denied"), "c", "v", 2.0)
            .await
            .unwrap_err();
        assert_eq!(
            denied.code.as_deref(),
            Some("openrouter_token_exchange_denied")
        );
        assert!(denied.terminal);
        let bad = exchange_code_with(&format!("http://{address}/bad"), "c", "v", 2.0)
            .await
            .unwrap_err();
        assert_eq!(
            bad.code.as_deref(),
            Some("openrouter_token_exchange_invalid")
        );
    }
}
