//! Dashboard OAuth provider status/disconnect and in-browser device-code flow routes
//! (`hermes_cli/web_routers/oauth.py`).
//!
//! Bounded port:
//! * `GET /api/providers/oauth` — curated OAuth/account provider catalog with non-secret
//!   token status (`token_preview` is at most the last six characters);
//! * `DELETE /api/providers/oauth/{provider_id}` — clear a provider's stored login (external
//!   CLI providers and inherited/other-profile logins refuse with a hint);
//! * `POST /api/providers/oauth/{provider_id}/start` + `GET .../poll/{session_id}` +
//!   `DELETE /api/providers/oauth/sessions/{session_id}` — bounded in-memory device-code
//!   sessions driven by an injectable [`ProviderOAuthFlow`] seam (production implements the
//!   Nous Portal device flow; tests inject a deterministic fake flow).
//!
//! No route serializes a full access/refresh token. Calls to the driver run off the request
//! loop and profile state changes use the shared profile write lock.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_config::credentials::ProfileEnv;
use hermes_providers::oauth::{self, anthropic, minimax, nous, store, xai};
use hermes_providers::pool::{
    self as credential_pool, AUTH_TYPE_OAUTH, Credential, Pool, Strategy,
};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{OAuthSession, json_error, query_value, state_write_lock};

const SESSION_TTL_SECONDS: f64 = 15.0 * 60.0;
const MAX_SESSIONS: usize = 64;
const TOKEN_PREVIEW_VISIBLE: usize = 6;

#[derive(Clone, Copy, Debug)]
struct OAuthCard {
    id: &'static str,
    name: &'static str,
    flow: &'static str,
    cli_command: &'static str,
    docs_url: &'static str,
    completion: Option<&'static str>,
}

const OAUTH_PROVIDER_CATALOG: [OAuthCard; 7] = [
    OAuthCard {
        id: "nous",
        name: "Nous Portal",
        flow: "device_code",
        cli_command: "hermes auth add nous",
        docs_url: "https://portal.nousresearch.com",
        completion: None,
    },
    OAuthCard {
        id: "openai-codex",
        name: "ChatGPT or Codex Subscription",
        flow: "device_code",
        cli_command: "hermes auth add openai-codex",
        docs_url: "https://platform.openai.com/docs",
        completion: None,
    },
    OAuthCard {
        id: "qwen-oauth",
        name: "Qwen (legacy Qwen CLI login, discontinued)",
        flow: "external",
        cli_command: "hermes model",
        docs_url: "https://github.com/QwenLM/qwen-code",
        completion: Some("saved_model"),
    },
    OAuthCard {
        id: "minimax-oauth",
        name: "MiniMax (OAuth)",
        flow: "device_code",
        cli_command: "hermes auth add minimax-oauth",
        docs_url: "https://www.minimax.io",
        completion: None,
    },
    OAuthCard {
        id: "xai-oauth",
        name: "xAI Grok OAuth (SuperGrok / Premium+)",
        flow: "device_code",
        cli_command: "hermes auth add xai-oauth",
        docs_url: "https://hermes-agent.nousresearch.com/docs/guides/xai-grok-oauth",
        completion: None,
    },
    OAuthCard {
        id: "anthropic",
        name: "Anthropic Account",
        flow: "external",
        cli_command: "hermes auth add anthropic",
        docs_url: "https://docs.claude.com/en/api/getting-started",
        completion: None,
    },
    OAuthCard {
        id: "claude-code",
        name: "Anthropic OAuth: Required Extra Usage Credits to Use Subscription",
        flow: "external",
        cli_command: "claude setup-token",
        docs_url: "https://docs.claude.com/en/docs/claude-code",
        completion: None,
    },
];

fn card_for(provider_id: &str) -> Option<&'static OAuthCard> {
    OAUTH_PROVIDER_CATALOG
        .iter()
        .find(|card| card.id == provider_id)
}

/// Last-six-chars display preview (`_truncate_token`); JWTs show the signature tail only.
pub(super) fn truncate_token(value: &str, visible: usize) -> String {
    if value.is_empty() {
        return String::new();
    }
    let tail = if value.matches('.').count() >= 2 {
        value.rsplit('.').next().unwrap_or(value)
    } else {
        value
    };
    let chars: Vec<char> = tail.chars().collect();
    if chars.len() <= visible {
        tail.to_owned()
    } else {
        let start = chars.len() - visible;
        format!("…{}", chars[start..].iter().collect::<String>())
    }
}

fn preview(value: &str) -> String {
    truncate_token(value, TOKEN_PREVIEW_VISIBLE)
}

fn env_value(root: &Path, name: &str) -> Option<String> {
    let profile_env = ProfileEnv::load(root);
    profile_env
        .resolve(name, |variable| std::env::var(variable).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn credential_expired(credential: &Credential, now: f64) -> bool {
    if let Some(expires_at) = credential.expires_at.as_deref() {
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&expires_at.replace(' ', "T")) {
            return parsed.timestamp_millis() as f64 / 1000.0 <= now;
        }
        if let Ok(epoch) = expires_at.trim().parse::<f64>() {
            return epoch <= now;
        }
    }
    for key in ["expires_at_ms", "expires_at"] {
        if let Some(extra) = credential.extra.get(key) {
            let millis = extra.as_f64().or_else(|| {
                extra
                    .as_str()
                    .and_then(|text| text.trim().parse::<f64>().ok())
            });
            if let Some(value) = millis {
                let seconds = if value > 1_000_000_000_000.0 {
                    value / 1000.0
                } else {
                    value
                };
                if seconds <= now {
                    return true;
                }
            }
        }
    }
    false
}

fn load_pool_entry(root: &Path, provider: &str) -> Option<Credential> {
    let pool = Pool::load(root, provider, Strategy::for_profile(root, provider)).ok()?;
    pool.entries()
        .iter()
        .find(|entry| {
            entry.auth_type == AUTH_TYPE_OAUTH
                && !entry.runtime_key().trim().is_empty()
                && entry.last_status.as_deref() != Some(credential_pool::STATUS_DEAD)
        })
        .cloned()
}

fn credential_status(credential: &Credential, source: &str, source_label: &str, now: f64) -> Value {
    let token = credential.runtime_key();
    let mut status = json!({
        "logged_in": !token.trim().is_empty(),
        "source": source,
        "source_label": source_label,
        "token_preview": preview(token),
        "expires_at": credential.expires_at,
        "has_refresh_token": credential
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty()),
    });
    if let Some(last_refresh) = &credential.last_refresh {
        status["last_refresh"] = json!(last_refresh);
    }
    let _ = now;
    status
}

fn pool_status(root: &Path, provider: &str, now: f64) -> Option<(Value, Credential)> {
    let entry = load_pool_entry(root, provider)?;
    let label = format!(
        "Credential pool ({})",
        if entry.label.trim().is_empty() {
            provider
        } else {
            entry.label.trim()
        }
    );
    Some((
        credential_status(&entry, "credential_pool", &label, now),
        entry,
    ))
}

fn status_for(provider_id: &str, root: &Path, now: f64) -> Value {
    let stored = oauth::stored_credential(root, provider_id);
    match provider_id {
        "nous" => {
            let state = store::load_provider_state(root, "nous");
            let free_tier = state.as_ref().is_some_and(nous::is_guest_state);
            let pool = pool_status(root, "nous", now);
            let mut status = if let Some((status, _)) = &pool {
                status.clone()
            } else if let Some(credential) = stored
                .as_ref()
                .filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                let portal = credential
                    .extra
                    .get("portal_base_url")
                    .and_then(Value::as_str)
                    .unwrap_or(oauth::DEFAULT_NOUS_PORTAL_URL);
                let mut status = credential_status(credential, "nous_portal", portal, now);
                status["last_refresh"] = credential
                    .last_refresh
                    .clone()
                    .map_or(Value::Null, Value::String);
                status
            } else {
                json!({"logged_in": false})
            };
            status["free_tier"] = json!(free_tier);
            status["account_tier"] = state
                .as_ref()
                .and_then(|state| state.get("account_tier"))
                .cloned()
                .unwrap_or(Value::Null);
            status
        }
        "openai-codex" => {
            if let Some((mut status, _)) = pool_status(root, "openai-codex", now) {
                status["source"] = json!("credential_pool");
                return status;
            }
            if let Some(credential) =
                stored.filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                let mut status =
                    credential_status(&credential, "openai_codex", "OpenAI Codex", now);
                status["last_refresh"] = credential
                    .last_refresh
                    .clone()
                    .map_or(Value::Null, Value::String);
                return status;
            }
            json!({"logged_in": false})
        }
        "qwen-oauth" => {
            if let Some((status, _)) = pool_status(root, "qwen-oauth", now) {
                return status;
            }
            if let Some(credential) =
                stored.filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                let auth_file = credential
                    .extra
                    .get("auth_file")
                    .and_then(Value::as_str)
                    .unwrap_or("Qwen CLI");
                return credential_status(&credential, "qwen_cli", auth_file, now);
            }
            json!({"logged_in": false})
        }
        "minimax-oauth" => {
            if let Some((status, _)) = pool_status(root, "minimax-oauth", now) {
                return status;
            }
            if let Some(credential) =
                stored.filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                let region = credential
                    .extra
                    .get("region")
                    .and_then(Value::as_str)
                    .unwrap_or("global");
                let label = format!("MiniMax ({region})");
                let mut status = credential_status(&credential, "minimax_oauth", &label, now);
                status["has_refresh_token"] = json!(
                    credential
                        .refresh_token
                        .as_deref()
                        .is_some_and(|token| !token.trim().is_empty())
                );
                return status;
            }
            json!({"logged_in": false})
        }
        "xai-oauth" => {
            if let Some((status, _)) = pool_status(root, "xai-oauth", now) {
                return status;
            }
            if let Some(credential) =
                stored.filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                let mut status = credential_status(&credential, "xai_oauth", "xAI Grok OAuth", now);
                status["last_refresh"] = credential
                    .last_refresh
                    .clone()
                    .map_or(Value::Null, Value::String);
                return status;
            }
            json!({"logged_in": false})
        }
        "anthropic" => {
            if let Ok(pool) =
                Pool::load(root, "anthropic", Strategy::for_profile(root, "anthropic"))
            {
                let entry = pool.entries().iter().find(|entry| {
                    let source = entry.source.as_str();
                    entry.auth_type == AUTH_TYPE_OAUTH
                        && source != "claude_code"
                        && !source.starts_with("env:")
                        && entry.last_status.as_deref() != Some(credential_pool::STATUS_DEAD)
                        && !entry.runtime_key().trim().is_empty()
                        && (!credential_expired(entry, now)
                            || entry
                                .refresh_token
                                .as_deref()
                                .is_some_and(|token| !token.trim().is_empty()))
                });
                if let Some(entry) = entry {
                    let label = format!(
                        "Credential pool ({})",
                        if entry.label.trim().is_empty() {
                            "anthropic"
                        } else {
                            entry.label.trim()
                        }
                    );
                    return credential_status(entry, "credential_pool", &label, now);
                }
            }
            if let Some(value) =
                env_value(root, "ANTHROPIC_API_KEY").or_else(|| env_value(root, "ANTHROPIC_TOKEN"))
            {
                return json!({
                    "logged_in": true,
                    "source": "env_var",
                    "source_label": "ANTHROPIC_API_KEY",
                    "token_preview": preview(&value),
                    "expires_at": null,
                    "has_refresh_token": false,
                });
            }
            if let Some(credential) =
                stored.filter(|credential| !credential.runtime_key().trim().is_empty())
            {
                return credential_status(&credential, "anthropic_oauth", "Anthropic OAuth", now);
            }
            json!({"logged_in": false})
        }
        "claude-code" => {
            if let Some(credentials) = anthropic::read_claude_code_credentials() {
                let status = json!({
                    "logged_in": true,
                    "source": "claude_code",
                    "source_label": "Claude Code",
                    "token_preview": preview(&credentials.access_token),
                    "expires_at": chrono::DateTime::from_timestamp_millis(credentials.expires_at_ms)
                        .map(|at| at.to_rfc3339()),
                    "has_refresh_token": false,
                });
                return status;
            }
            json!({"logged_in": false})
        }
        _ => json!({"logged_in": false}),
    }
}

fn disconnect_command(card: &OAuthCard) -> Option<String> {
    if card.id != "claude-code" {
        return None;
    }
    if cfg!(target_os = "windows") {
        Some(
            "if (Test-Path -LiteralPath \"$HOME/.claude/.credentials.json\") { Remove-Item -LiteralPath \"$HOME/.claude/.credentials.json\" -Force -ErrorAction Stop }"
                .to_owned(),
        )
    } else if cfg!(target_os = "macos") {
        Some("security delete-generic-password -s \"Claude Code-credentials\" 2>/dev/null; rm -f ~/.claude/.credentials.json".to_owned())
    } else {
        Some("rm -f ~/.claude/.credentials.json".to_owned())
    }
}

fn disconnect_hint(card: &OAuthCard, status: &Value) -> Option<String> {
    if card.flow == "external" && card.id != "anthropic" {
        if disconnect_command(card).is_some() {
            return Some(
                "Managed outside Hermes — run the disconnect command to remove it.".to_owned(),
            );
        }
        return Some("Managed by that provider's CLI; remove it there.".to_owned());
    }
    if status.get("source").and_then(Value::as_str) == Some("env_var") {
        return Some("Remove the API key from Settings → Keys instead.".to_owned());
    }
    if status.get("inherited").and_then(Value::as_bool) == Some(true) {
        return Some(format!(
            "Signed in through the default profile; disconnect it there. `hermes -p <profile> auth add {}` gives this profile a login of its own.",
            card.id
        ));
    }
    None
}

fn is_hermes_minted_anthropic_oauth(row: &Map<String, Value>) -> bool {
    if row.get("auth_type").and_then(Value::as_str) != Some(AUTH_TYPE_OAUTH) {
        return false;
    }
    let source = row.get("source").and_then(Value::as_str).unwrap_or("");
    source != "claude_code" && !source.starts_with("env:")
}

fn clear_anthropic_oauth(root: &Path) -> std::io::Result<bool> {
    let mut document = store::read_document(root)?;
    let mut cleared = false;
    if let Some(pool) = document
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
        && let Some(Value::Array(rows)) = pool.get_mut("anthropic")
    {
        let before = rows.len();
        rows.retain(|row| {
            !row.as_object()
                .is_some_and(is_hermes_minted_anthropic_oauth)
        });
        if rows.len() != before {
            cleared = true;
        }
        if rows.is_empty() {
            pool.remove("anthropic");
        }
    }
    if cleared {
        store::write_document(root, &document)?;
    }
    Ok(cleared)
}

/// `GET /api/providers/oauth`.
pub(super) async fn list_oauth_providers(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        let providers: Vec<Value> = OAUTH_PROVIDER_CATALOG
            .iter()
            .map(|card| {
                let status = status_for(card.id, &root, now);
                let hint = disconnect_hint(card, &status);
                let mut row = Map::new();
                row.insert("id".to_owned(), json!(card.id));
                row.insert("name".to_owned(), json!(card.name));
                row.insert("flow".to_owned(), json!(card.flow));
                row.insert("cli_command".to_owned(), json!(card.cli_command));
                row.insert("docs_url".to_owned(), json!(card.docs_url));
                row.insert(
                    "disconnect_hint".to_owned(),
                    hint.clone().map_or(Value::Null, Value::String),
                );
                row.insert(
                    "disconnect_command".to_owned(),
                    disconnect_command(card).map_or(Value::Null, Value::String),
                );
                row.insert("disconnectable".to_owned(), json!(hint.is_none()));
                row.insert("status".to_owned(), status);
                if let Some(completion) = card.completion {
                    row.insert("completion".to_owned(), json!(completion));
                }
                Value::Object(row)
            })
            .collect();
        json!({"providers": providers})
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list OAuth providers",
        ),
    }
}

/// `DELETE /api/providers/oauth/{provider_id}`.
pub(super) async fn disconnect_oauth_provider(
    State(state): State<GatewayState>,
    AxumPath(provider_id): AxumPath<String>,
) -> Response {
    let Some(card) = card_for(&provider_id) else {
        let available: Vec<&str> = OAUTH_PROVIDER_CATALOG.iter().map(|card| card.id).collect();
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Unknown provider: {provider_id}. Available: {}",
                available.join(", ")
            ),
        );
    };
    let card = *card;
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        let status = status_for(card.id, &root, now);
        if let Some(hint) = disconnect_hint(&card, &status) {
            if card.flow == "external" && card.id != "anthropic" && hint.starts_with("Managed") {
                return Err((StatusCode::BAD_REQUEST, hint));
            }
            if status.get("source").and_then(Value::as_str) == Some("env_var")
                || status.get("inherited").and_then(Value::as_bool) == Some(true)
            {
                return Err((StatusCode::BAD_REQUEST, hint));
            }
        }
        if card.id == "anthropic" {
            match clear_anthropic_oauth(&root) {
                Ok(true) => return Ok(json!({"ok": true, "provider": card.id})),
                Ok(false) => {
                    return Err((
                        StatusCode::CONFLICT,
                        format!("No stored credentials were removed for {}.", card.name),
                    ));
                }
                Err(_) => {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to remove stored credentials for {}.", card.name),
                    ));
                }
            }
        }
        if card.flow == "external" && card.id != "anthropic" {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{} cannot be disconnected automatically.", card.name),
            ));
        }
        let cleared = credential_pool::clear_provider_auth(&root, Some(card.id))
            .ok()
            .flatten()
            .is_some_and(|pair| pair.1);
        if card.id == "nous" {
            nous::clear_shared_state(&root);
        }
        if !cleared {
            return Err((
                StatusCode::CONFLICT,
                format!("No stored credentials were removed for {}.", card.name),
            ));
        }
        Ok(json!({"ok": true, "provider": card.id}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to disconnect OAuth provider",
        ),
    }
}

#[derive(Clone, Debug)]
pub(super) struct OAuthFlowStart {
    pub flow: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in: u64,
    pub poll_interval: u64,
    pub fields: Map<String, Value>,
}

#[derive(Clone, Debug)]
pub(super) enum OAuthFlowPoll {
    Pending,
    Approved {
        account_email: Option<String>,
        model: Option<String>,
    },
    Error {
        message: String,
        reason: Option<String>,
    },
}

/// Injectable device-code driver. Tests implement a deterministic fake flow; production's
/// [`DefaultOAuthFlow`] implements the Nous Portal, xAI and MiniMax device-code flows and
/// rejects external-CLI providers.
#[async_trait]
pub(super) trait ProviderOAuthFlow: Send + Sync {
    async fn start(&self, provider_id: &str, root: &Path) -> Result<OAuthFlowStart, String>;
    async fn poll(
        &self,
        provider_id: &str,
        root: &Path,
        fields: &Map<String, Value>,
    ) -> Result<OAuthFlowPoll, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DefaultOAuthFlow;

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
}

#[async_trait]
impl ProviderOAuthFlow for DefaultOAuthFlow {
    async fn start(&self, provider_id: &str, root: &Path) -> Result<OAuthFlowStart, String> {
        match provider_id {
            "nous" => start_nous(root).await,
            "xai-oauth" => start_xai(root).await,
            "minimax-oauth" => start_minimax(root).await,
            other => Err(format!(
                "{other} device-code login is not available in this bounded dashboard flow; run `hermes auth add {other}`."
            )),
        }
    }

    async fn poll(
        &self,
        provider_id: &str,
        root: &Path,
        fields: &Map<String, Value>,
    ) -> Result<OAuthFlowPoll, String> {
        match provider_id {
            "nous" => poll_nous(root, fields).await,
            "xai-oauth" => poll_xai(root, fields).await,
            "minimax-oauth" => poll_minimax(root, fields).await,
            other => Err(format!("{other} polling is not available")),
        }
    }
}

async fn start_nous(root: &Path) -> Result<OAuthFlowStart, String> {
    let portal = env_value(root, "HERMES_PORTAL_BASE_URL")
        .or_else(|| env_value(root, "NOUS_PORTAL_BASE_URL"))
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned());
    let portal = portal.trim_end_matches('/').to_owned();
    let inference = env_value(root, "NOUS_INFERENCE_BASE_URL")
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned());
    let inference = inference.trim_end_matches('/').to_owned();
    let client = http_client()?;
    let device = oauth::request_device_code(
        &client,
        &portal,
        oauth::DEFAULT_NOUS_CLIENT_ID,
        Some(oauth::DEFAULT_NOUS_SCOPE),
    )
    .await
    .map_err(|error| error.to_string())?;
    let poll_interval = device.interval.clamp(1, 5);
    let mut fields = Map::new();
    fields.insert("device_code".to_owned(), json!(device.device_code));
    fields.insert("portal".to_owned(), json!(portal));
    fields.insert("inference".to_owned(), json!(inference));
    fields.insert("client_id".to_owned(), json!(oauth::DEFAULT_NOUS_CLIENT_ID));
    fields.insert("scope".to_owned(), json!(oauth::DEFAULT_NOUS_SCOPE));
    fields.insert("interval".to_owned(), json!(poll_interval));
    fields.insert("expires_in".to_owned(), json!(device.expires_in));
    Ok(OAuthFlowStart {
        flow: "device_code".to_owned(),
        user_code: device.user_code,
        verification_url: device.verification_uri_complete,
        expires_in: device.expires_in,
        poll_interval,
        fields,
    })
}

async fn poll_nous(root: &Path, fields: &Map<String, Value>) -> Result<OAuthFlowPoll, String> {
    let portal = fields
        .get("portal")
        .and_then(Value::as_str)
        .unwrap_or(oauth::DEFAULT_NOUS_PORTAL_URL)
        .trim_end_matches('/')
        .to_owned();
    let client_id = fields
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(oauth::DEFAULT_NOUS_CLIENT_ID);
    let device_code = fields
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    if device_code.is_empty() {
        return Ok(OAuthFlowPoll::Error {
            message: "Device-code session is missing its device_code.".to_owned(),
            reason: Some("invalid_session".to_owned()),
        });
    }
    let client = http_client()?;
    let response = client
        .post(format!("{portal}/api/oauth/token"))
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
        .send()
        .await
        .map_err(|_| "Could not reach the Nous Portal token endpoint.".to_owned())?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(|error| error.to_string())?;
    if status == 200 {
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Token endpoint returned invalid JSON".to_owned())?;
        let Value::Object(tokens) = payload else {
            return Err("Token endpoint returned invalid JSON".to_owned());
        };
        if tokens
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|token| token.trim().is_empty())
        {
            return Err("Token response did not include access_token".to_owned());
        }
        let inference = fields
            .get("inference")
            .and_then(Value::as_str)
            .unwrap_or(oauth::DEFAULT_NOUS_INFERENCE_URL);
        let scope = fields
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or(oauth::DEFAULT_NOUS_SCOPE);
        let mut credential = Credential::api_key("nous-oauth".to_owned(), String::new(), None);
        credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
        credential.source = oauth::NOUS_DEVICE_CODE_SOURCE.to_owned();
        credential.inference_base_url = Some(inference.trim_end_matches('/').to_owned());
        credential.base_url = credential.inference_base_url.clone();
        credential
            .extra
            .insert("portal_base_url".to_owned(), json!(portal));
        credential
            .extra
            .insert("client_id".to_owned(), json!(client_id));
        credential.extra.insert("scope".to_owned(), json!(scope));
        credential
            .extra
            .insert("token_type".to_owned(), json!("Bearer"));
        oauth::apply_tokens(&mut credential, &tokens);
        credential.extra.insert(
            "scope".to_owned(),
            tokens.get("scope").cloned().unwrap_or_else(|| json!(scope)),
        );
        credential.extra.insert(
            "grant_obtained_at".to_owned(),
            json!(chrono::Utc::now().to_rfc3339()),
        );
        let _guard = state_write_lock();
        nous::save_login_state(root, &credential, store::ActiveMode::IfUnset)
            .map_err(|error| error.to_string())?;
        let mut pool = Pool::load(root, "nous", Strategy::for_profile(root, "nous"))
            .map_err(|error| error.to_string())?;
        let label = credential_pool::label_from_token(credential.runtime_key(), "nous-oauth");
        let mut pooled = credential.clone();
        pooled.label = label;
        let _ = pool.add(pooled);
        return Ok(OAuthFlowPoll::Approved {
            account_email: None,
            model: None,
        });
    }
    let payload: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let error = payload
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let description = payload
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match error.as_str() {
        "authorization_pending" | "slow_down" => Ok(OAuthFlowPoll::Pending),
        "expired_token" => Ok(OAuthFlowPoll::Error {
            message: "The sign-in code expired before it was approved in the browser.".to_owned(),
            reason: Some("expired".to_owned()),
        }),
        "access_denied" => Ok(OAuthFlowPoll::Error {
            message: "Sign-in was declined in the browser.".to_owned(),
            reason: Some("denied".to_owned()),
        }),
        _ => Ok(OAuthFlowPoll::Error {
            message: if description.is_empty() {
                format!("Token endpoint returned HTTP {status}.")
            } else {
                format!("Token endpoint returned HTTP {status}: {description}")
            },
            reason: Some(error).filter(|code| !code.is_empty()),
        }),
    }
}

async fn start_xai(root: &Path) -> Result<OAuthFlowStart, String> {
    let discovery_url = env_value(root, "HERMES_XAI_OAUTH_DISCOVERY_URL")
        .or_else(|| env_value(root, "XAI_OAUTH_DISCOVERY_URL"))
        .unwrap_or_else(xai::discovery_url);
    let client = http_client()?;
    let discovery = xai::discover_with(&client, &discovery_url, 20.0)
        .await
        .map_err(|error| error.to_string())?;
    let device_endpoint = discovery
        .device_authorization_endpoint
        .clone()
        .or_else(|| {
            env_value(root, "HERMES_XAI_OAUTH_DEVICE_CODE_URL")
                .or_else(|| env_value(root, "HERMES_XAI_OAUTH_DEVICE_URL"))
                .or_else(|| env_value(root, "XAI_OAUTH_DEVICE_CODE_URL"))
        })
        .unwrap_or_else(xai::device_code_url);
    let device =
        xai::request_device_code_with(&client, &device_endpoint, xai::CLIENT_ID, xai::SCOPE)
            .await
            .map_err(|error| error.to_string())?;
    let verification = if device.verification_uri_complete.is_empty() {
        device.verification_uri.clone()
    } else {
        device.verification_uri_complete.clone()
    };
    let base_candidate = env_value(root, "HERMES_XAI_BASE_URL")
        .or_else(|| env_value(root, "XAI_BASE_URL"))
        .unwrap_or_default();
    let base_url = xai::validate_inference_base_url(&base_candidate, xai::DEFAULT_BASE_URL);
    let poll_interval = device.interval.clamp(1, 5);
    let mut fields = Map::new();
    fields.insert("device_code".to_owned(), json!(device.device_code));
    fields.insert("token_endpoint".to_owned(), json!(discovery.token_endpoint));
    fields.insert("client_id".to_owned(), json!(xai::CLIENT_ID));
    fields.insert("interval".to_owned(), json!(poll_interval));
    fields.insert("expires_in".to_owned(), json!(device.expires_in));
    fields.insert("base_url".to_owned(), json!(base_url));
    Ok(OAuthFlowStart {
        flow: "device_code".to_owned(),
        user_code: device.user_code,
        verification_url: verification,
        expires_in: device.expires_in,
        poll_interval,
        fields,
    })
}

async fn poll_xai(root: &Path, fields: &Map<String, Value>) -> Result<OAuthFlowPoll, String> {
    let token_endpoint = fields
        .get("token_endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "xAI OAuth session is missing its token_endpoint.".to_owned())?;
    let device_code = fields
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "xAI OAuth session is missing its device_code.".to_owned())?;
    let client = http_client()?;
    match xai::poll_device_token_once(&client, token_endpoint, xai::CLIENT_ID, device_code).await {
        Ok(xai::DeviceTokenPoll::Pending | xai::DeviceTokenPoll::SlowDown) => {
            Ok(OAuthFlowPoll::Pending)
        }
        Ok(xai::DeviceTokenPoll::Approved(payload)) => {
            let base_url = fields
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or(xai::DEFAULT_BASE_URL);
            let login = xai::login_from_token_payload(&payload, token_endpoint, base_url)
                .map_err(|error| error.to_string())?;
            let _guard = state_write_lock();
            xai::save_provider_state(root, &login, store::ActiveMode::IfUnset)
                .map_err(|error| error.to_string())?;
            let mut pool = Pool::load(root, "xai-oauth", Strategy::for_profile(root, "xai-oauth"))
                .map_err(|error| error.to_string())?;
            let label = credential_pool::label_from_token(&login.access_token, "xai-oauth");
            pool.add(xai::pool_credential(&login, label))
                .map_err(|error| error.to_string())?;
            Ok(OAuthFlowPoll::Approved {
                account_email: None,
                model: None,
            })
        }
        Err(error) => Ok(OAuthFlowPoll::Error {
            message: error.message,
            reason: error.code,
        }),
    }
}

async fn start_minimax(root: &Path) -> Result<OAuthFlowStart, String> {
    let region_raw = env_value(root, "HERMES_MINIMAX_OAUTH_REGION")
        .or_else(|| env_value(root, "MINIMAX_OAUTH_REGION"))
        .unwrap_or_else(|| "global".to_owned());
    let region = if region_raw.eq_ignore_ascii_case("cn") {
        "cn"
    } else {
        "global"
    };
    let (portal_default, inference_default) = minimax::endpoints(region);
    let portal = env_value(root, "HERMES_MINIMAX_OAUTH_PORTAL_URL")
        .or_else(|| env_value(root, "MINIMAX_OAUTH_PORTAL_URL"))
        .or_else(|| env_value(root, "HERMES_MINIMAX_OAUTH_BASE_URL"))
        .or_else(|| env_value(root, "MINIMAX_OAUTH_BASE_URL"))
        .unwrap_or(portal_default);
    let inference = env_value(root, "HERMES_MINIMAX_OAUTH_INFERENCE_URL")
        .or_else(|| env_value(root, "HERMES_MINIMAX_OAUTH_INFERENCE_BASE_URL"))
        .unwrap_or(inference_default);
    let (verifier, challenge, state) = minimax::pkce_pair();
    let client = http_client()?;
    let payload =
        minimax::request_user_code(&client, &portal, minimax::CLIENT_ID, &challenge, &state)
            .await
            .map_err(|error| error.to_string())?;
    let user_code = payload
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let verification = payload
        .get("verification_uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let expired_in = payload
        .get("expired_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(300);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let expires_in = if minimax::expired_in_is_unix_ms(expired_in, now_ms) {
        ((expired_in - now_ms) / 1000).max(1) as u64
    } else {
        expired_in.max(1) as u64
    };
    let interval_ms = payload.get("interval").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    });
    let poll_interval = interval_ms
        .map(|millis| (millis / 1000).max(1) as u64)
        .unwrap_or(2)
        .clamp(1, 5);
    let mut fields = Map::new();
    fields.insert("portal".to_owned(), json!(portal));
    fields.insert("inference".to_owned(), json!(inference));
    fields.insert("region".to_owned(), json!(region));
    fields.insert("user_code".to_owned(), json!(user_code));
    fields.insert("verifier".to_owned(), json!(verifier));
    fields.insert("expired_in".to_owned(), json!(expired_in));
    fields.insert("interval_ms".to_owned(), json!(interval_ms));
    Ok(OAuthFlowStart {
        flow: "device_code".to_owned(),
        user_code,
        verification_url: verification,
        expires_in,
        poll_interval,
        fields,
    })
}

async fn poll_minimax(root: &Path, fields: &Map<String, Value>) -> Result<OAuthFlowPoll, String> {
    let portal = fields
        .get("portal")
        .and_then(Value::as_str)
        .unwrap_or(minimax::GLOBAL_BASE)
        .trim_end_matches('/')
        .to_owned();
    let inference = fields
        .get("inference")
        .and_then(Value::as_str)
        .unwrap_or(minimax::GLOBAL_INFERENCE)
        .to_owned();
    let region = fields
        .get("region")
        .and_then(Value::as_str)
        .unwrap_or("global");
    let user_code = fields
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verifier = fields.get("verifier").and_then(Value::as_str).unwrap_or("");
    if user_code.is_empty() || verifier.is_empty() {
        return Ok(OAuthFlowPoll::Error {
            message: "MiniMax OAuth session is missing its user_code or verifier.".to_owned(),
            reason: Some("invalid_session".to_owned()),
        });
    }
    let client = http_client()?;
    match minimax::poll_token_once(&client, &portal, minimax::CLIENT_ID, user_code, verifier).await
    {
        Ok(minimax::UserCodePoll::Pending) => Ok(OAuthFlowPoll::Pending),
        Ok(minimax::UserCodePoll::Approved(payload)) => {
            let login = minimax::login_from_payload(&payload, region, &portal, &inference)
                .map_err(|error| error.to_string())?;
            let _guard = state_write_lock();
            minimax::save_provider_state(root, &login, store::ActiveMode::IfUnset)
                .map_err(|error| error.to_string())?;
            let mut pool = Pool::load(
                root,
                "minimax-oauth",
                Strategy::for_profile(root, "minimax-oauth"),
            )
            .map_err(|error| error.to_string())?;
            let label = credential_pool::label_from_token(&login.access_token, "minimax-oauth");
            pool.add(minimax::pool_credential(&login, label))
                .map_err(|error| error.to_string())?;
            Ok(OAuthFlowPoll::Approved {
                account_email: None,
                model: None,
            })
        }
        Err(error) => Ok(OAuthFlowPoll::Error {
            message: error.message,
            reason: error.code,
        }),
    }
}

fn session_json(session: &OAuthSession) -> Value {
    json!({
        "session_id": session.session_id,
        "status": session.status,
        "error_message": session.error_message,
        "expires_at": session.expires_at,
        "reason": session.reason,
        "account_email": session.account_email,
        "model": session.model,
        "handoff": null,
        "handoff_status": null,
        "retryable": null,
        "retry_after": null,
    })
}

fn cleanup_sessions(sessions: &mut HashMap<String, OAuthSession>, now: f64) {
    sessions.retain(|_, session| now - session.created_at_epoch < SESSION_TTL_SECONDS);
    if sessions.len() >= MAX_SESSIONS {
        let mut ordered: Vec<(String, f64)> = sessions
            .iter()
            .map(|(id, session)| (id.clone(), session.created_at_epoch))
            .collect();
        ordered.sort_by(|left, right| left.1.total_cmp(&right.1));
        let remove = sessions.len().saturating_sub(MAX_SESSIONS - 1);
        for (id, _) in ordered.into_iter().take(remove) {
            sessions.remove(&id);
        }
    }
}

/// `POST /api/providers/oauth/{provider_id}/start`.
pub(super) async fn start_oauth_login(
    State(state): State<GatewayState>,
    AxumPath(provider_id): AxumPath<String>,
) -> Response {
    let Some(card) = card_for(&provider_id).copied() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown provider {provider_id}"),
        );
    };
    if card.flow == "external" {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "{provider_id} uses an external CLI; run `{}` manually",
                card.cli_command
            ),
        );
    }
    if card.flow != "device_code" {
        return json_error(StatusCode::BAD_REQUEST, "Unsupported flow");
    }
    let driver = state.dashboard.oauth_driver();
    let root = state.profile_root.clone();
    let flow_result = driver.start(&provider_id, &root).await;
    let start = match flow_result {
        Ok(start) => start,
        Err(message) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to start OAuth login: {message}"),
            );
        }
    };
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let session_id = uuid::Uuid::new_v4().simple().to_string();
    let session = OAuthSession {
        session_id: session_id.clone(),
        provider: provider_id.clone(),
        status: "pending".to_owned(),
        error_message: None,
        reason: None,
        account_email: None,
        model: None,
        created_at_epoch: now,
        expires_at: now + start.expires_in as f64,
        fields: start.fields.clone(),
    };
    {
        let mut sessions = state.dashboard.oauth_sessions();
        cleanup_sessions(&mut sessions, now);
        sessions.insert(session_id.clone(), session);
    }
    Json(json!({
        "session_id": session_id,
        "flow": start.flow,
        "user_code": start.user_code,
        "verification_url": start.verification_url,
        "expires_in": start.expires_in,
        "poll_interval": start.poll_interval,
    }))
    .into_response()
}

/// `POST /api/providers/oauth/{provider_id}/submit` (no in-dashboard PKCE flow is ported).
pub(super) async fn submit_oauth_code(
    State(_state): State<GatewayState>,
    AxumPath(provider_id): AxumPath<String>,
    _body: Bytes,
) -> Response {
    json_error(
        StatusCode::BAD_REQUEST,
        format!("submit not supported for {provider_id}"),
    )
}

/// `GET /api/providers/oauth/{provider_id}/poll/{session_id}`.
pub(super) async fn poll_oauth_session(
    State(state): State<GatewayState>,
    AxumPath((provider_id, session_id)): AxumPath<(String, String)>,
) -> Response {
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let session = {
        let sessions = state.dashboard.oauth_sessions();
        sessions.get(&session_id).cloned()
    };
    let Some(mut session) = session else {
        return json_error(StatusCode::NOT_FOUND, "Session not found or expired");
    };
    if session.provider != provider_id {
        return json_error(StatusCode::BAD_REQUEST, "Provider mismatch for session");
    }
    if session.status == "pending" && now > session.expires_at {
        session.status = "error".to_owned();
        session.error_message = Some("The sign-in code expired before it was approved.".to_owned());
        session.reason = Some("timeout".to_owned());
        if let Some(existing) = state.dashboard.oauth_sessions().get_mut(&session_id) {
            existing.status = session.status.clone();
            existing.error_message = session.error_message.clone();
            existing.reason = session.reason.clone();
        }
        return Json(session_json(&session)).into_response();
    }
    if session.status == "pending" {
        let driver = state.dashboard.oauth_driver();
        let root = state.profile_root.clone();
        let fields = session.fields.clone();
        match driver.poll(&provider_id, &root, &fields).await {
            Ok(OAuthFlowPoll::Pending) => {}
            Ok(OAuthFlowPoll::Approved {
                account_email,
                model,
            }) => {
                session.status = "approved".to_owned();
                session.account_email = account_email;
                session.model = model;
            }
            Ok(OAuthFlowPoll::Error { message, reason }) => {
                session.status = "error".to_owned();
                session.error_message = Some(message);
                session.reason = reason;
            }
            Err(message) => {
                session.status = "error".to_owned();
                session.error_message = Some(message);
            }
        }
        if let Some(existing) = state.dashboard.oauth_sessions().get_mut(&session_id) {
            if existing.status == "pending" {
                existing.status = session.status.clone();
                existing.error_message = session.error_message.clone();
                existing.reason = session.reason.clone();
                existing.account_email = session.account_email.clone();
                existing.model = session.model.clone();
            } else {
                session = existing.clone();
            }
        }
    }
    Json(session_json(&session)).into_response()
}

/// `DELETE /api/providers/oauth/sessions/{session_id}`.
pub(super) async fn cancel_oauth_session(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let removed = {
        let mut sessions = state.dashboard.oauth_sessions();
        sessions.remove(&session_id)
    };
    match removed {
        Some(_) => Json(json!({"ok": true, "session_id": session_id})).into_response(),
        None => Json(json!({
            "ok": false,
            "message": "session not found",
            "session_id": session_id,
        }))
        .into_response(),
    }
}

/// `GET /api/providers/oauth/nous/handoff` (bounded read: this port has no shared guest
/// handoff poller, so the route reports no handoff rather than 404).
pub(super) async fn nous_handoff_status(
    State(_state): State<GatewayState>,
    uri: axum::http::Uri,
) -> Response {
    let _since = query_value(uri.query(), "since");
    Json(json!({
        "updated_at": null,
        "handoff": null,
        "handoff_status": null,
    }))
    .into_response()
}

/// Router fragment for OAuth provider routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/api/providers/oauth", get(list_oauth_providers))
        .route(
            "/api/providers/oauth/nous/handoff",
            get(nous_handoff_status),
        )
        .route(
            "/api/providers/oauth/sessions/{session_id}",
            delete(cancel_oauth_session),
        )
        .route(
            "/api/providers/oauth/{provider_id}",
            delete(disconnect_oauth_provider),
        )
        .route(
            "/api/providers/oauth/{provider_id}/start",
            post(start_oauth_login),
        )
        .route(
            "/api/providers/oauth/{provider_id}/submit",
            post(submit_oauth_code),
        )
        .route(
            "/api/providers/oauth/{provider_id}/poll/{session_id}",
            get(poll_oauth_session),
        )
}

#[cfg(test)]
mod oauth_flow_tests {
    use super::*;
    use axum::extract::Form;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    fn write_env(root: &Path, lines: &[(&str, &str)]) {
        let body: String = lines
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect();
        std::fs::write(root.join(".env"), body).unwrap();
    }

    #[tokio::test]
    async fn default_flow_xai_device_code_round_trips_and_persists_login() {
        #[derive(Clone, Default)]
        struct XaiState {
            polls: Arc<Mutex<usize>>,
            base: Arc<Mutex<String>>,
        }
        async fn discovery(State(state): State<XaiState>) -> Json<Value> {
            let base = state.base.lock().unwrap().clone();
            Json(json!({
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}/oauth/token"),
                "device_authorization_endpoint": format!("{base}/oauth2/device/code"),
            }))
        }
        async fn device() -> Json<Value> {
            Json(json!({
                "device_code": "xai-dev",
                "user_code": "XAI-CODE",
                "verification_uri": "https://auth.xai.invalid/device",
                "verification_uri_complete": "https://auth.xai.invalid/device?code=XAI-CODE",
                "expires_in": 600,
                "interval": 1,
            }))
        }
        async fn token(
            State(state): State<XaiState>,
            Form(form): Form<Vec<(String, String)>>,
        ) -> Response {
            assert!(form.contains(&("device_code".to_owned(), "xai-dev".to_owned())));
            let mut polls = state.polls.lock().unwrap();
            *polls += 1;
            if *polls == 1 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "authorization_pending"})),
                )
                    .into_response();
            }
            Json(json!({
                "access_token": "xai-access",
                "refresh_token": "xai-refresh",
                "token_type": "Bearer",
                "expires_in": 3600,
            }))
            .into_response()
        }
        let state = XaiState::default();
        let app = axum::Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/oauth2/device/code", post(device))
            .route("/oauth/token", post(token))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        *state.base.lock().unwrap() = base.clone();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let discovery_url = format!("{base}/.well-known/openid-configuration");
        write_env(
            root.path(),
            &[
                ("HERMES_XAI_OAUTH_DISCOVERY_URL", &discovery_url),
                ("HERMES_XAI_BASE_URL", &format!("{base}/v1")),
            ],
        );
        let start = DefaultOAuthFlow
            .start("xai-oauth", root.path())
            .await
            .unwrap();
        assert_eq!(start.flow, "device_code");
        assert_eq!(start.user_code, "XAI-CODE");
        assert_eq!(
            start.verification_url,
            "https://auth.xai.invalid/device?code=XAI-CODE"
        );
        let pending = DefaultOAuthFlow
            .poll("xai-oauth", root.path(), &start.fields)
            .await
            .unwrap();
        assert!(matches!(pending, OAuthFlowPoll::Pending));
        let approved = DefaultOAuthFlow
            .poll("xai-oauth", root.path(), &start.fields)
            .await
            .unwrap();
        assert!(matches!(approved, OAuthFlowPoll::Approved { .. }));
        let state_value: Value =
            serde_json::from_str(&std::fs::read_to_string(root.path().join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            state_value["providers"]["xai-oauth"]["tokens"]["access_token"],
            "xai-access"
        );
        assert_eq!(
            state_value["credential_pool"]["xai-oauth"][0]["access_token"],
            "xai-access"
        );
    }

    #[tokio::test]
    async fn default_flow_minimax_user_code_round_trips_and_persists_login() {
        #[derive(Clone, Default)]
        struct MiniState {
            polls: Arc<Mutex<usize>>,
        }
        async fn code(
            State(_): State<MiniState>,
            Form(form): Form<Vec<(String, String)>>,
        ) -> Json<Value> {
            let state = form
                .iter()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            Json(json!({
                "user_code": "MM-CODE",
                "verification_uri": "https://minimax.invalid/device",
                "expired_in": 600,
                "interval": 2000,
                "state": state,
            }))
        }
        async fn token(
            State(state): State<MiniState>,
            Form(_): Form<Vec<(String, String)>>,
        ) -> Json<Value> {
            let mut polls = state.polls.lock().unwrap();
            *polls += 1;
            if *polls == 1 {
                return Json(json!({"status": "pending"}));
            }
            Json(json!({
                "status": "success",
                "access_token": "mm-access",
                "refresh_token": "mm-refresh",
                "expired_in": 3600,
                "token_type": "Bearer",
            }))
        }
        let state = MiniState::default();
        let app = axum::Router::new()
            .route("/oauth/code", post(code))
            .route("/oauth/token", post(token))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        write_env(
            root.path(),
            &[
                ("HERMES_MINIMAX_OAUTH_PORTAL_URL", &base),
                (
                    "HERMES_MINIMAX_OAUTH_INFERENCE_URL",
                    &format!("{base}/anthropic"),
                ),
            ],
        );
        let start = DefaultOAuthFlow
            .start("minimax-oauth", root.path())
            .await
            .unwrap();
        assert_eq!(start.user_code, "MM-CODE");
        assert_eq!(start.verification_url, "https://minimax.invalid/device");
        assert_eq!(start.expires_in, 600);
        assert_eq!(start.poll_interval, 2);
        let pending = DefaultOAuthFlow
            .poll("minimax-oauth", root.path(), &start.fields)
            .await
            .unwrap();
        assert!(matches!(pending, OAuthFlowPoll::Pending));
        let approved = DefaultOAuthFlow
            .poll("minimax-oauth", root.path(), &start.fields)
            .await
            .unwrap();
        assert!(matches!(approved, OAuthFlowPoll::Approved { .. }));
        let document: Value =
            serde_json::from_str(&std::fs::read_to_string(root.path().join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            document["providers"]["minimax-oauth"]["access_token"],
            "mm-access"
        );
        assert_eq!(
            document["credential_pool"]["minimax-oauth"][0]["access_token"],
            "mm-access"
        );
    }
}
