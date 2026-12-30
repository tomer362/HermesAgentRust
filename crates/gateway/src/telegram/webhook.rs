//! Telegram webhook receive mode, modelled on upstream
//! `plugins/platforms/telegram/adapter.py` (`_start_webhook_mode`).
//!
//! Polling and a webhook are exclusive. When a webhook URL is configured, `connect` registers it
//! with `setWebhook` (carrying the mandatory `secret_token`) instead of calling `deleteWebhook`,
//! and `listen` serves POST updates on the configured host/port/path. Requests missing or
//! presenting the wrong `X-Telegram-Bot-Api-Secret-Token` are refused before parsing.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use anyhow::Context;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_WEBHOOK_HOST: &str = "0.0.0.0";
pub const DEFAULT_WEBHOOK_PORT: u16 = 8443;
pub const DEFAULT_WEBHOOK_PATH: &str = "/telegram";
pub const WEBHOOK_SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
pub const WEBHOOK_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const WEBHOOK_ALLOWED_UPDATES: &[&str] = &[
    "message",
    "edited_message",
    "message_reaction",
    "callback_query",
    "inline_query",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramWebhookConfig {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub secret: String,
}

fn extra_str(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

impl TelegramWebhookConfig {
    /// Parse `webhook_url` / `TELEGRAM_WEBHOOK_URL`. Returns `Ok(None)` in polling mode and
    /// `Err` when webhook mode is requested but incomplete (missing secret or invalid URL).
    pub fn from_config(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let Some(url) = extra_str(extra, "webhook_url", "TELEGRAM_WEBHOOK_URL", env) else {
            return Ok(None);
        };
        let parsed = reqwest::Url::parse(&url)
            .map_err(|error| format!("invalid Telegram webhook_url: {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("Telegram webhook_url must be an http(s) URL with a host".to_owned());
        }
        let secret = extra_str(extra, "webhook_secret", "TELEGRAM_WEBHOOK_SECRET", env)
            .ok_or_else(|| {
                "TELEGRAM_WEBHOOK_SECRET is required in webhook mode; the endpoint accepts forged \
                 updates without it"
                    .to_owned()
            })?;
        let host = extra_str(extra, "webhook_host", "TELEGRAM_WEBHOOK_HOST", env)
            .unwrap_or_else(|| DEFAULT_WEBHOOK_HOST.to_owned());
        let port = extra_str(extra, "webhook_port", "TELEGRAM_WEBHOOK_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(DEFAULT_WEBHOOK_PORT);
        let configured_path = extra_str(extra, "webhook_path", "TELEGRAM_WEBHOOK_PATH", env);
        let path = configured_path
            .filter(|path| !path.trim().is_empty())
            .map(|path| {
                if path.starts_with('/') {
                    path
                } else {
                    format!("/{path}")
                }
            })
            .unwrap_or_else(|| {
                let parsed_path = parsed.path().trim_matches('/');
                if parsed_path.is_empty() {
                    DEFAULT_WEBHOOK_PATH.to_owned()
                } else {
                    format!("/{parsed_path}")
                }
            });
        Ok(Some(Self {
            url,
            host,
            port,
            path,
            secret,
        }))
    }

    /// `setWebhook` request body including the secret token and update types.
    pub fn set_webhook_body(&self) -> Value {
        serde_json::json!({
            "url": self.url,
            "secret_token": self.secret,
            "allowed_updates": WEBHOOK_ALLOWED_UPDATES,
            "drop_pending_updates": false,
        })
    }
}

/// Constant-time secret header check (missing/empty secret always refuses).
pub fn verify_secret(expected: &str, provided: Option<&str>) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(provided) = provided else {
        return false;
    };
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

struct WebhookState {
    secret: String,
    updates: mpsc::Sender<Value>,
}

async fn webhook_handler(
    State(state): State<std::sync::Arc<WebhookState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > WEBHOOK_MAX_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response();
    }
    let provided = headers
        .get(WEBHOOK_SECRET_HEADER)
        .and_then(|value| value.to_str().ok());
    if !verify_secret(&state.secret, provided) {
        return (StatusCode::UNAUTHORIZED, "invalid secret token").into_response();
    }
    let update: Value = match serde_json::from_slice(&body) {
        Ok(update @ Value::Object(_)) => update,
        _ => return (StatusCode::BAD_REQUEST, "invalid JSON").into_response(),
    };
    if state.updates.send(update).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, "listener stopped").into_response();
    }
    (StatusCode::OK, "ok").into_response()
}

/// Bind and serve the webhook router on `config.host:config.port` (port 0 picks an ephemeral
/// port). `ready` receives the bound address; the server shuts down when `shutdown` fires.
pub async fn serve_webhook(
    config: &TelegramWebhookConfig,
    updates: mpsc::Sender<Value>,
    ready: tokio::sync::oneshot::Sender<SocketAddr>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port))
        .await
        .with_context(|| {
            format!(
                "bind the Telegram webhook on {}:{}",
                config.host, config.port
            )
        })?;
    let address = listener.local_addr()?;
    let _ = ready.send(address);
    let state = std::sync::Arc::new(WebhookState {
        secret: config.secret.clone(),
        updates,
    });
    let router = Router::new()
        .route(&config.path, post(webhook_handler))
        .with_state(state)
        .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY_BYTES + 1));
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .context("Telegram webhook server")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extra(pairs: &[(&str, &str)]) -> BTreeMap<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), Value::String((*value).to_owned())))
            .collect()
    }

    #[test]
    fn polling_mode_has_no_webhook_config() {
        let none = |_: &str| None;
        assert_eq!(
            TelegramWebhookConfig::from_config(&BTreeMap::new(), &none),
            Ok(None)
        );
    }

    #[test]
    fn webhook_config_requires_secret_and_valid_url() {
        let none = |_: &str| None;
        let missing_secret = extra(&[("webhook_url", "https://bot.example/telegram")]);
        let error = TelegramWebhookConfig::from_config(&missing_secret, &none).unwrap_err();
        assert!(error.contains("TELEGRAM_WEBHOOK_SECRET"));
        let bad_url = extra(&[
            ("webhook_url", "ftp://bot.example/x"),
            ("webhook_secret", "s"),
        ]);
        assert!(TelegramWebhookConfig::from_config(&bad_url, &none).is_err());
        let valid = extra(&[
            ("webhook_url", "https://bot.example/hook"),
            ("webhook_secret", "s3cret"),
            ("webhook_host", "127.0.0.1"),
            ("webhook_port", "8444"),
        ]);
        let parsed = TelegramWebhookConfig::from_config(&valid, &none)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.url, "https://bot.example/hook");
        assert_eq!(parsed.path, "/hook");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8444);
        assert_eq!(parsed.secret, "s3cret");
        let body = parsed.set_webhook_body();
        assert_eq!(body["url"], "https://bot.example/hook");
        assert_eq!(body["secret_token"], "s3cret");
        assert_eq!(body["allowed_updates"][0], "message");
        assert_eq!(body["drop_pending_updates"], false);
    }

    #[test]
    fn env_fallback_derives_path_and_defaults() {
        let env = |name: &str| match name {
            "TELEGRAM_WEBHOOK_URL" => Some("https://bot.example".to_owned()),
            "TELEGRAM_WEBHOOK_SECRET" => Some("env-secret".to_owned()),
            _ => None,
        };
        let parsed = TelegramWebhookConfig::from_config(&BTreeMap::new(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.path, "/telegram");
        assert_eq!(parsed.port, 8443);
        assert_eq!(parsed.host, "0.0.0.0");
        assert_eq!(parsed.secret, "env-secret");
    }

    #[test]
    fn secret_check_is_exact_and_refuses_empty() {
        assert!(verify_secret("abc", Some("abc")));
        assert!(!verify_secret("abc", Some("ab")));
        assert!(!verify_secret("abc", None));
        assert!(!verify_secret("", Some("")));
    }
}
