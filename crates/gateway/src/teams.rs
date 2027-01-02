//! Microsoft Teams adapter (Bot Framework webhook + REST activities), ported from upstream
//! `plugins/platforms/teams/adapter.py`.
//!
//! Inbound is an authenticated Bot Framework webhook (`/api/messages`): bearer JWTs are verified
//! against Bot Framework RS256 JWKS (or an injected [`TeamsTokenVerifier`]), activities normalize
//! personal/group/channel conversations, mention gating, replies, and attachments downloaded with
//! SSRF/media-policy checks and cached in the profile media cache. Outbound obtains a cached
//! client-credentials Bot Framework token, posts/updates/deletes activities, and sends media by
//! reference or as a base64 data URI. Adaptive Card approval actions are not wired (gap noted).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

type AuthzEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub const MAX_MESSAGE_LENGTH: usize = 28000;
pub const DEFAULT_PORT: u16 = 3978;
pub const WEBHOOK_PATH: &str = "/api/messages";
pub const WEBHOOK_MAX_BODY_BYTES: usize = 1024 * 1024;
pub const DEFAULT_SERVICE_URL: &str = "https://smba.trafficmanager.net/teams/";
const DEFAULT_BOTFRAMEWORK_SCOPE: &str = "https://api.botframework.com/.default";
const DEFAULT_JWKS_URL: &str = "https://login.botframework.com/v1/.well-known/keys";
const ALLOWED_SERVICE_HOSTS: [&str; 2] = [
    "smba.trafficmanager.net",
    "smba.infra.gov.teams.microsoft.us",
];
const DEFAULT_MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
const DEDUP_LIMIT: usize = 1000;
const SENT_ID_LIMIT: usize = 500;

/// Authorization env names declared by upstream `teams/adapter.py` registration.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("TEAMS_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("TEAMS_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

#[derive(Debug, Clone)]
pub struct TeamsConfig {
    pub client_id: String,
    pub client_secret: String,
    pub tenant_id: String,
    pub port: u16,
    pub host: Option<String>,
    pub service_url: String,
    pub token_url: String,
    pub jwks_url: String,
    pub require_mention: bool,
    pub max_media_bytes: u64,
    pub max_message_length: usize,
    pub allow_private_urls: bool,
}

impl Default for TeamsConfig {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            tenant_id: String::new(),
            port: DEFAULT_PORT,
            host: None,
            service_url: DEFAULT_SERVICE_URL.to_owned(),
            token_url: String::new(),
            jwks_url: DEFAULT_JWKS_URL.to_owned(),
            require_mention: false,
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
            max_message_length: MAX_MESSAGE_LENGTH,
            allow_private_urls: false,
        }
    }
}

fn extra_text(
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

fn parse_flag(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match extra.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => parse_flag(text, default),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env(env_name).map_or(default, |text| parse_flag(&text, default)),
    }
}

impl TeamsConfig {
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        tenant_id: impl Into<String>,
    ) -> Self {
        let tenant_id = tenant_id.into().trim().to_owned();
        Self {
            client_id: client_id.into().trim().to_owned(),
            client_secret: client_secret.into().trim().to_owned(),
            token_url: format!("https://login.microsoftonline.com/{tenant_id}/oauth2/v2.0/token"),
            tenant_id,
            ..Self::default()
        }
    }

    /// Parse `platforms.teams` extra with `TEAMS_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let port = extra_text(extra, "port", "TEAMS_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let host = extra_text(extra, "host", "TEAMS_HOST", env);
        let service_url = extra_text(extra, "service_url", "TEAMS_SERVICE_URL", env)
            .unwrap_or_else(|| defaults.service_url.clone());
        let service_url = if service_url.ends_with('/') {
            service_url
        } else {
            format!("{service_url}/")
        };
        let client_id = extra_text(extra, "client_id", "TEAMS_CLIENT_ID", env).unwrap_or_default();
        let client_secret =
            extra_text(extra, "client_secret", "TEAMS_CLIENT_SECRET", env).unwrap_or_default();
        let tenant_id = extra_text(extra, "tenant_id", "TEAMS_TENANT_ID", env).unwrap_or_default();
        let token_url = extra_text(extra, "token_url", "TEAMS_TOKEN_URL", env).unwrap_or_default();
        let token_url = if token_url.is_empty() {
            format!("https://login.microsoftonline.com/{tenant_id}/oauth2/v2.0/token")
        } else {
            token_url
        };
        let jwks_url = extra_text(extra, "jwks_url", "TEAMS_JWKS_URL", env)
            .unwrap_or_else(|| defaults.jwks_url.clone());
        let max_message_length =
            extra_text(extra, "max_message_length", "TEAMS_MAX_MESSAGE_LENGTH", env)
                .and_then(|raw| raw.parse::<usize>().ok())
                .map_or(defaults.max_message_length, |value| {
                    value.clamp(500, MAX_MESSAGE_LENGTH)
                });
        Self {
            client_id,
            client_secret,
            tenant_id,
            port,
            host: host.filter(|value| !value.is_empty()),
            service_url,
            token_url,
            jwks_url,
            require_mention: extra_bool(
                extra,
                "require_mention",
                "TEAMS_REQUIRE_MENTION",
                defaults.require_mention,
                env,
            ),
            max_media_bytes: extra_text(extra, "max_media_bytes", "TEAMS_MAX_MEDIA_BYTES", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.max_media_bytes)
                .max(1),
            max_message_length,
            allow_private_urls: extra_bool(
                extra,
                "allow_private_urls",
                "TEAMS_ALLOW_PRIVATE_URLS",
                defaults.allow_private_urls,
                env,
            ),
        }
    }

    pub fn configured(&self) -> bool {
        !self.client_id.trim().is_empty()
            && !self.client_secret.trim().is_empty()
            && !self.tenant_id.trim().is_empty()
    }
}

fn base64url_decode(raw: &str) -> Option<Vec<u8>> {
    let mut clean: Vec<u8> = raw
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    while clean.ends_with(b"=") {
        clean.pop();
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in clean {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let combined = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((combined >> 18) & 63) as usize] as char);
        out.push(TABLE[((combined >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((combined >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(combined & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn validate_service_url(raw: &str, allow_private: bool) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
    } else {
        if parsed.scheme() != "https" || !ALLOWED_SERVICE_HOSTS.contains(&host.as_str()) {
            return None;
        }
        if parsed.port().is_some_and(|port| port != 443) {
            return None;
        }
    }
    let text = parsed.as_str().trim_end_matches('/');
    Some(format!("{text}/"))
}

fn validate_token_url(raw: &str, allow_private: bool) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        return Some(parsed.to_string());
    }
    if parsed.scheme() != "https"
        || host != "login.microsoftonline.com"
        || parsed.port().is_some_and(|port| port != 443)
    {
        return None;
    }
    Some(parsed.to_string())
}

fn validate_jwks_url(raw: &str, allow_private: bool) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        return Some(parsed.to_string());
    }
    if parsed.scheme() != "https"
        || !matches!(
            host.as_str(),
            "login.botframework.com" | "login.microsoftonline.com" | "login.microsoft.com"
        )
        || parsed.port().is_some_and(|port| port != 443)
    {
        return None;
    }
    Some(parsed.to_string())
}

fn is_botframework_attachment_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.port().is_some_and(|port| port != 443) {
        return false;
    }
    parsed
        .host_str()
        .is_some_and(|host| ALLOWED_SERVICE_HOSTS.contains(&host.to_ascii_lowercase().as_str()))
}

fn mime_for_filename(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("ogg" | "opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("pdf") => "application/pdf",
        Some("doc" | "docx") => {
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        }
        Some("txt" | "md") => "text/plain",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn media_kind_for_mime(mime: &str) -> MediaKind {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

fn attachment_type_for_mime(mime: &str) -> MessageType {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        MessageType::Photo
    } else if mime.starts_with("video/") {
        MessageType::Video
    } else if mime.starts_with("audio/") {
        MessageType::Audio
    } else {
        MessageType::Document
    }
}

// ---------------------------------------------------------------------------
// JWT verification (Bot Framework RS256 JWKS or injected verifier)
// ---------------------------------------------------------------------------

/// Verifier for inbound Bot Framework bearer tokens. Tests/embedders can inject an implementation
/// through [`TeamsPlatform::with_verifier`].
#[async_trait]
pub trait TeamsTokenVerifier: Send + Sync {
    async fn verify(&self, token: &str) -> Result<Value, String>;
}

#[derive(Clone)]
struct JwkKey {
    n: Vec<u8>,
    e: Vec<u8>,
}

struct DefaultTeamsVerifier {
    client: reqwest::Client,
    jwks_url: String,
    audience: String,
    keys: Mutex<HashMap<String, JwkKey>>,
    fetched_at: Mutex<Option<Instant>>,
}

impl DefaultTeamsVerifier {
    fn new(client: reqwest::Client, jwks_url: String, audience: String) -> Self {
        Self {
            client,
            jwks_url,
            audience,
            keys: Mutex::default(),
            fetched_at: Mutex::default(),
        }
    }

    async fn refresh_keys(&self) -> Result<(), String> {
        let response = self
            .client
            .get(&self.jwks_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| format!("fetch Bot Framework signing keys: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Bot Framework signing keys returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|error| format!("parse Bot Framework signing keys: {error}"))?;
        let mut parsed = HashMap::new();
        for key in payload
            .get("keys")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if key.get("kty").and_then(Value::as_str) != Some("RSA") {
                continue;
            }
            let Some(kid) = key.get("kid").and_then(Value::as_str) else {
                continue;
            };
            let Some(n) = key
                .get("n")
                .and_then(Value::as_str)
                .and_then(base64url_decode)
            else {
                continue;
            };
            let Some(e) = key
                .get("e")
                .and_then(Value::as_str)
                .and_then(base64url_decode)
            else {
                continue;
            };
            parsed.insert(kid.to_owned(), JwkKey { n, e });
        }
        if parsed.is_empty() {
            return Err("Bot Framework signing keys response had no RSA keys".to_owned());
        }
        *self
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = parsed;
        *self
            .fetched_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        Ok(())
    }
}

#[async_trait]
impl TeamsTokenVerifier for DefaultTeamsVerifier {
    async fn verify(&self, token: &str) -> Result<Value, String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err("malformed JWT".to_owned());
        }
        let header: Value = serde_json::from_slice(
            &base64url_decode(parts[0]).ok_or_else(|| "invalid JWT header encoding".to_owned())?,
        )
        .map_err(|_| "invalid JWT header JSON".to_owned())?;
        if header.get("alg").and_then(Value::as_str) != Some("RS256") {
            return Err("unsupported JWT algorithm".to_owned());
        }
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .ok_or_else(|| "JWT header missing kid".to_owned())?
            .to_owned();
        let payload_bytes =
            base64url_decode(parts[1]).ok_or_else(|| "invalid JWT payload encoding".to_owned())?;
        let claims: Value = serde_json::from_slice(&payload_bytes)
            .map_err(|_| "invalid JWT payload JSON".to_owned())?;
        let signature = base64url_decode(parts[2])
            .ok_or_else(|| "invalid JWT signature encoding".to_owned())?;
        let message = format!("{}.{}", parts[0], parts[1]);
        let key = {
            let keys = self
                .keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            keys.get(&kid).cloned()
        };
        let stale = self
            .fetched_at
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .is_none_or(|at| at.elapsed() > Duration::from_secs(3600));
        let key = match key {
            Some(key) if !stale => key,
            _ => {
                self.refresh_keys().await?;
                self.keys
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&kid)
                    .cloned()
                    .ok_or_else(|| "JWT kid not found in Bot Framework signing keys".to_owned())?
            }
        };
        let components = RsaPublicKeyComponents {
            n: key.n.as_slice(),
            e: key.e.as_slice(),
        };
        components
            .verify(&RSA_PKCS1_2048_8192_SHA256, message.as_bytes(), &signature)
            .map_err(|_| "JWT signature verification failed".to_owned())?;
        let now = now_seconds();
        let exp = claims
            .get("exp")
            .and_then(Value::as_f64)
            .ok_or_else(|| "JWT missing exp".to_owned())?;
        if exp <= now {
            return Err("JWT expired".to_owned());
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_f64)
            && nbf > now + 60.0
        {
            return Err("JWT not yet valid".to_owned());
        }
        let issuer = claims
            .get("iss")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if issuer.trim_end_matches('/') != "https://api.botframework.com" {
            return Err("JWT issuer is not the Bot Framework".to_owned());
        }
        let audience_ok = match claims.get("aud") {
            Some(Value::String(aud)) => aud == &self.audience,
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str() == Some(self.audience.as_str())),
            _ => false,
        };
        if !audience_ok {
            return Err("JWT audience does not match the Teams app id".to_owned());
        }
        Ok(claims)
    }
}

#[derive(Debug, Clone)]
struct TeamsError {
    status: u16,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for TeamsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            write!(
                formatter,
                "Teams Bot Framework request failed: {}",
                self.message
            )
        } else {
            write!(
                formatter,
                "Teams Bot Framework error (HTTP {}): {}",
                self.status, self.message
            )
        }
    }
}

impl std::error::Error for TeamsError {}

impl TeamsError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            message: message.into(),
            retry_after: None,
        }
    }

    fn kind(&self) -> SendErrorKind {
        match self.status {
            400 | 413 | 422 => SendErrorKind::BadFormat,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            429 => SendErrorKind::RateLimited,
            0 => SendErrorKind::Transient,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }
}

struct SeenActivities {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenActivities {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        if self.set.contains(id) {
            return false;
        }
        if self.order.len() >= DEDUP_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(id.to_owned());
        self.set.insert(id.to_owned());
        true
    }
}

struct Inner {
    client: reqwest::Client,
    config: TeamsConfig,
    service_url: String,
    token_url: String,
    platform_config: PlatformConfig,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    authz_env: Option<AuthzEnv>,
    verifier: Arc<dyn TeamsTokenVerifier>,
    dedup: Mutex<SeenActivities>,
    sent_ids: Mutex<VecDeque<String>>,
    conv_service_urls: Mutex<HashMap<String, String>>,
    conv_types: Mutex<HashMap<String, String>>,
    token_cache: tokio::sync::Mutex<Option<(String, Instant)>>,
    approval_registry: Mutex<Option<Arc<crate::approval::ApprovalRegistry>>>,
    clarify_registry: Mutex<Option<Arc<crate::clarify::ClarifyRegistry>>>,
    approval_previews: Mutex<HashMap<String, (String, Option<String>)>>,
    approval_cards: Mutex<HashMap<String, (String, String, Value)>>,
    draft_messages: Mutex<HashMap<(String, i64), String>>,
}

impl Inner {
    fn env_value(&self, name: &str) -> Option<String> {
        match &self.authz_env {
            Some(env) => env(name),
            None => hermes_config::credentials::get(name),
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut output = text.to_owned();
        if !self.config.client_secret.is_empty() {
            output = output.replace(&self.config.client_secret, "<redacted>");
        }
        output
    }

    fn sender_authorized(&self, source: &SessionSource) -> bool {
        let env = |name: &str| self.env_value(name);
        is_authorized_with_config(
            source,
            &authz_names(),
            None,
            &env,
            Some(&self.platform_config),
        )
    }

    fn service_url_for(&self, chat_id: &str) -> String {
        self.conv_service_urls
            .lock()
            .ok()
            .and_then(|urls| urls.get(chat_id).cloned())
            .unwrap_or_else(|| self.service_url.clone())
    }

    async fn bearer_token(&self) -> Result<String, TeamsError> {
        let mut guard = self.token_cache.lock().await;
        if let Some((token, expires_at)) = guard.as_ref()
            && *expires_at > Instant::now() + Duration::from_secs(300)
        {
            return Ok(token.clone());
        }
        let started = Instant::now();
        let form = [
            ("grant_type", "client_credentials"),
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", self.config.client_secret.as_str()),
            ("scope", DEFAULT_BOTFRAMEWORK_SCOPE),
        ];
        let response = self
            .client
            .post(&self.token_url)
            .timeout(Duration::from_secs(15))
            .form(&form)
            .send()
            .await
            .map_err(|error| TeamsError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = payload
                .get("error_description")
                .or_else(|| payload.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(TeamsError {
                status,
                message: self.redact(&message),
                retry_after: retry_header,
            });
        }
        let Some(token) = payload
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
        else {
            return Err(TeamsError::transport(
                "Bot Framework token response missing access_token",
            ));
        };
        let expires_in = payload
            .get("expires_in")
            .and_then(|value| match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.parse::<f64>().ok(),
                _ => None,
            })
            .unwrap_or(3600.0)
            .max(1.0);
        let expires_at = started + Duration::from_secs_f64(expires_in);
        if Instant::now() >= expires_at {
            return Err(TeamsError::transport(
                "Bot Framework token expired while it was being requested",
            ));
        }
        *guard = Some((token.clone(), expires_at));
        Ok(token)
    }

    fn configured_proxy(&self) -> Option<String> {
        self.platform_config
            .extra
            .get("proxy_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    async fn fetch_attachment_bytes(&self, url: &str) -> Result<(Vec<u8>, Option<String>), String> {
        let policy = FetchPolicy {
            allow_private: self.config.allow_private_urls,
            max_bytes: self.config.max_media_bytes,
            proxy_platform_env: Some("TEAMS_PROXY"),
            configured_proxy: self.configured_proxy(),
            ..FetchPolicy::default()
        };
        let mut headers: Vec<(String, String)> = Vec::new();
        if is_botframework_attachment_url(url) {
            match self.bearer_token().await {
                Ok(token) => headers.push(("Authorization".to_owned(), format!("Bearer {token}"))),
                Err(error) => eprintln!(
                    "[teams] could not acquire Bot Framework token for attachment: {error}"
                ),
            }
        }
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let fetched =
            media::fetch_media_with_headers(&self.client, url, &header_refs, &policy).await?;
        Ok((fetched.bytes, fetched.content_type))
    }

    async fn cache_attachment(
        &self,
        attachment: &Value,
        profile: &Path,
    ) -> Option<MediaAttachment> {
        let content_type = attachment
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let content_url = attachment
            .get("contentUrl")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty());
        let att_name = attachment
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if (matches!(content_type.as_str(), "text/html" | "text/plain") && content_url.is_none())
            || content_type.starts_with("application/vnd.microsoft.card")
        {
            return None;
        }
        let (bytes, filename, mime) =
            if content_type == "application/vnd.microsoft.teams.file.download.info" {
                let content = attachment.get("content");
                let download_url = content.and_then(|content| {
                    content
                        .get("downloadUrl")
                        .or_else(|| content.get("download_url"))
                        .and_then(Value::as_str)
                        .filter(|url| !url.is_empty())
                })?;
                let file_type = content
                    .and_then(|content| {
                        content
                            .get("fileType")
                            .or_else(|| content.get("file_type"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default()
                    .trim_start_matches('.');
                let filename = if att_name.is_empty() {
                    if file_type.is_empty() {
                        "document".to_owned()
                    } else {
                        format!("document.{file_type}")
                    }
                } else {
                    att_name.clone()
                };
                let mime = mime_for_filename(&filename).to_owned();
                let (bytes, _) = self.fetch_attachment_bytes(download_url).await.ok()?;
                (bytes, filename, mime)
            } else {
                let url = content_url?;
                if content_type.starts_with("image/") {
                    let (bytes, fetched_type) = self.fetch_attachment_bytes(url).await.ok()?;
                    let mime = fetched_type
                        .filter(|kind| kind.to_ascii_lowercase().starts_with("image/"))
                        .unwrap_or_else(|| {
                            if content_type.is_empty() {
                                "image/png".to_owned()
                            } else {
                                content_type.clone()
                            }
                        });
                    let extension = mime
                        .split('/')
                        .nth(1)
                        .unwrap_or("png")
                        .split(';')
                        .next()
                        .unwrap_or("png");
                    let filename = if att_name.is_empty() {
                        format!("image.{extension}")
                    } else {
                        att_name.clone()
                    };
                    (bytes, filename, mime)
                } else {
                    let (bytes, fetched_type) = self.fetch_attachment_bytes(url).await.ok()?;
                    let filename = if att_name.is_empty() {
                        url.split('?')
                            .next()
                            .and_then(|url| url.rsplit('/').next())
                            .filter(|name| !name.is_empty())
                            .unwrap_or("attachment.bin")
                            .to_owned()
                    } else {
                        att_name.clone()
                    };
                    let mime = fetched_type
                        .filter(|kind| !kind.is_empty() && kind != "application/octet-stream")
                        .or_else(|| {
                            (!content_type.is_empty() && content_type != "application/octet-stream")
                                .then(|| content_type.clone())
                        })
                        .unwrap_or_else(|| mime_for_filename(&filename).to_owned());
                    (bytes, filename, mime)
                }
            };
        if bytes.is_empty() || bytes.len() as u64 > self.config.max_media_bytes {
            return None;
        }
        let kind = media_kind_for_mime(&mime);
        let extension = Path::new(&filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!(".{ext}"))
            .unwrap_or_else(|| media::extension_for_mime(&mime, ".bin"));
        let path = media::cache_media_bytes(profile, kind, &extension, &bytes).ok()?;
        Some(MediaAttachment {
            kind: attachment_type_for_mime(&mime),
            location: path.to_string_lossy().into_owned(),
            mime_type: Some(mime),
            file_name: (!filename.is_empty()).then_some(filename),
        })
    }

    async fn post_activity(
        &self,
        chat_id: &str,
        method: reqwest::Method,
        activity_id: Option<&str>,
        activity: &Value,
        allow_reply_fallback: bool,
    ) -> Result<Value, TeamsError> {
        static CONV_ID_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[A-Za-z0-9:@\-_.]+$").unwrap());
        if !CONV_ID_RE.is_match(chat_id) {
            return Err(TeamsError {
                status: 400,
                message:
                    "chat_id contains characters outside the Bot Framework conversation ID set"
                        .to_owned(),
                retry_after: None,
            });
        }
        let service = self.service_url_for(chat_id);
        let base = format!("{service}v3/conversations/{chat_id}/activities");
        let url = match activity_id.filter(|id| !id.is_empty() && *id != "0") {
            Some(id) if CONV_ID_RE.is_match(id) => format!("{base}/{id}"),
            _ => base.clone(),
        };
        let token = self.bearer_token().await?;
        let result = self
            .send_activity_url(&token, method.clone(), &url, activity)
            .await;
        if result.is_err() && url != base && allow_reply_fallback {
            return self
                .send_activity_url(&token, method, &base, activity)
                .await;
        }
        result
    }

    async fn send_activity_url(
        &self,
        token: &str,
        method: reqwest::Method,
        url: &str,
        activity: &Value,
    ) -> Result<Value, TeamsError> {
        let response = self
            .client
            .request(method, url)
            .timeout(Duration::from_secs(30))
            .header("Authorization", format!("Bearer {token}"))
            .json(activity)
            .send()
            .await
            .map_err(|error| TeamsError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = payload
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(TeamsError {
                status,
                message: self.redact(&message),
                retry_after: retry_header,
            });
        }
        Ok(payload)
    }

    fn remember_sent(&self, id: Option<&str>) {
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return;
        };
        if let Ok(mut ids) = self.sent_ids.lock() {
            ids.push_back(id.to_owned());
            while ids.len() > SENT_ID_LIMIT {
                ids.pop_front();
            }
        }
    }

    fn mentions_bot(&self, activity: &Value, bot_ids: &HashSet<String>, text: &str) -> bool {
        let mentions: Vec<&Value> = activity
            .get("entities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entity| entity.get("type").and_then(Value::as_str) == Some("mention"))
            .collect();
        if mentions.is_empty() {
            return text.contains("<at>");
        }
        mentions.iter().any(|entity| {
            entity
                .pointer("/mentioned/id")
                .and_then(Value::as_str)
                .is_some_and(|id| bot_ids.contains(id))
        })
    }

    /// Normalize one Bot Framework activity into a gateway event.
    pub async fn normalize_activity(&self, activity: &Value) -> Option<MessageEvent> {
        if activity.get("type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let recipient_id = activity
            .pointer("/recipient/id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut bot_ids = HashSet::new();
        for id in [self.config.client_id.as_str(), recipient_id] {
            if id.is_empty() {
                continue;
            }
            let stripped = id.strip_prefix("28:").unwrap_or(id);
            bot_ids.insert(id.to_owned());
            bot_ids.insert(stripped.to_owned());
            bot_ids.insert(format!("28:{stripped}"));
        }
        let from_id = activity
            .pointer("/from/aadObjectId")
            .and_then(Value::as_str)
            .or_else(|| activity.pointer("/from/id").and_then(Value::as_str))
            .unwrap_or_default();
        let raw_from_id = activity
            .pointer("/from/id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if bot_ids.contains(from_id) || bot_ids.contains(raw_from_id) {
            return None;
        }
        let message_id = activity
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if let Some(id) = message_id.as_deref() {
            let mut dedup = self
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !dedup.insert(id) {
                return None;
            }
        }
        let conversation = activity.get("conversation")?;
        let conv_id = conversation.get("id").and_then(Value::as_str)?.to_owned();
        let conversation_type = conversation
            .get("conversationType")
            .and_then(Value::as_str)
            .unwrap_or("personal");
        let chat_type = match conversation_type {
            "groupChat" => ChatType::Group,
            "channel" => ChatType::Channel,
            _ => ChatType::Dm,
        };
        if let Ok(mut types) = self.conv_types.lock() {
            types.insert(conv_id.clone(), chat_type.as_str().to_owned());
        }
        if let Some(service_url) = activity.get("serviceUrl").and_then(Value::as_str)
            && let Some(validated) =
                validate_service_url(service_url, self.config.allow_private_urls)
            && let Ok(mut urls) = self.conv_service_urls.lock()
        {
            urls.insert(conv_id.clone(), validated);
        }
        let raw_text = activity
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let reply_to_id = activity
            .get("replyToId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if self.config.require_mention && conversation_type != "personal" {
            let reply_to_ours = reply_to_id.as_deref().is_some_and(|id| {
                self.sent_ids
                    .lock()
                    .ok()
                    .is_some_and(|ids| ids.iter().any(|sent| sent == id))
            });
            if !self.mentions_bot(activity, &bot_ids, &raw_text) && !reply_to_ours {
                return None;
            }
        }
        static AT_TAG_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"<at>[^<]*</at>\s*").unwrap());
        let text = AT_TAG_RE.replace_all(&raw_text, "").trim().to_owned();
        let from = activity.get("from");
        let user_name = from
            .and_then(|from| from.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut source = SessionSource::new(PlatformId::new("teams"), conv_id.clone());
        source.chat_name = conversation
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        source.chat_type = chat_type;
        source.user_id = (!from_id.is_empty()).then(|| from_id.to_owned());
        source.user_name = (!user_name.is_empty()).then(|| user_name.clone());
        source.thread_id = reply_to_id.clone();
        source.scope_id = conversation
            .get("tenantId")
            .and_then(Value::as_str)
            .filter(|tenant| !tenant.is_empty())
            .map(str::to_owned)
            .or_else(|| Some(self.config.tenant_id.clone()));
        source.message_id = message_id.clone();

        let attachments = activity
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut media = Vec::new();
        if !attachments.is_empty()
            && self.sender_authorized(&source)
            && let Some(profile) = self.profile.clone()
        {
            for attachment in &attachments {
                if let Some(cached) = self.cache_attachment(attachment, &profile).await {
                    media.push(cached);
                }
            }
        }
        if text.trim().is_empty() && media.is_empty() {
            return None;
        }
        let message_type = if media.is_empty() {
            if text.starts_with('/') {
                MessageType::Command
            } else {
                MessageType::Text
            }
        } else if media.iter().any(|item| item.kind == MessageType::Document) {
            MessageType::Document
        } else if media.iter().any(|item| item.kind == MessageType::Photo) {
            MessageType::Photo
        } else if media.iter().any(|item| item.kind == MessageType::Video) {
            MessageType::Video
        } else {
            MessageType::Audio
        };
        let timestamp = activity
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|date| {
                date.timestamp() as f64 + f64::from(date.timestamp_subsec_millis()) / 1000.0
            });
        Some(MessageEvent {
            text,
            message_type,
            source,
            message_id,
            media,
            reply_to_message_id: reply_to_id,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp,
            admission_seq: None,
        })
    }
}

pub struct TeamsPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<CancellationToken>>,
}

impl TeamsPlatform {
    pub fn new(config: TeamsConfig) -> Result<Self> {
        if !config.configured() {
            bail!("Teams requires client_id, client_secret and tenant_id");
        }
        let service_url = validate_service_url(&config.service_url, config.allow_private_urls)
            .ok_or_else(|| {
                anyhow::anyhow!("TEAMS_SERVICE_URL is not an allowed Bot Framework service URL")
            })?;
        let token_url = validate_token_url(&config.token_url, config.allow_private_urls)
            .ok_or_else(|| anyhow::anyhow!("Teams token URL is not allowed"))?;
        let jwks_url = validate_jwks_url(&config.jwks_url, config.allow_private_urls)
            .ok_or_else(|| anyhow::anyhow!("Teams JWKS URL is not allowed"))?;
        let client = crate::proxy::client_builder("TEAMS_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Teams HTTP client")?;
        let verifier: Arc<dyn TeamsTokenVerifier> = Arc::new(DefaultTeamsVerifier::new(
            client.clone(),
            jwks_url,
            config.client_id.clone(),
        ));
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                config,
                service_url,
                token_url,
                platform_config: PlatformConfig {
                    enabled: true,
                    enabled_explicit: true,
                    extra: BTreeMap::new(),
                },
                profile: None,
                media_policy: None,
                authz_env: None,
                verifier,
                dedup: Mutex::new(SeenActivities::new()),
                sent_ids: Mutex::default(),
                conv_service_urls: Mutex::default(),
                conv_types: Mutex::default(),
                token_cache: tokio::sync::Mutex::new(None),
                approval_registry: Mutex::default(),
                clarify_registry: Mutex::default(),
                approval_previews: Mutex::default(),
                approval_cards: Mutex::default(),
                draft_messages: Mutex::default(),
            }),
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    fn inner_mut(&mut self) -> &mut Inner {
        Arc::get_mut(&mut self.inner).expect("TeamsPlatform inner is uniquely owned while building")
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.inner_mut().profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.inner_mut().media_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        if let Some(configured) = extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("TEAMS_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.inner_mut().client = client;
        }
        self.inner_mut().platform_config.extra = extra;
        self
    }

    #[must_use]
    pub fn with_env(mut self, env: AuthzEnv) -> Self {
        self.inner_mut().authz_env = Some(env);
        self
    }

    #[must_use]
    pub fn with_verifier(mut self, verifier: Arc<dyn TeamsTokenVerifier>) -> Self {
        self.inner_mut().verifier = verifier;
        self
    }

    pub fn with_service_url(mut self, service_url: &str) -> Result<Self> {
        let validated = validate_service_url(service_url, self.inner.config.allow_private_urls)
            .ok_or_else(|| anyhow::anyhow!("service URL is not allowed"))?;
        self.inner_mut().service_url = validated;
        Ok(self)
    }

    pub fn config(&self) -> &TeamsConfig {
        &self.inner.config
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn normalize_activity(&self, activity: &Value) -> Option<MessageEvent> {
        self.inner.normalize_activity(activity).await
    }

    /// Send an Adaptive Card approval prompt bound to a live gateway approval request.
    pub async fn send_approval_card(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        let prompt_id = uuid::Uuid::new_v4().simple().to_string();
        let preview_command = truncate_chars(&card.command, 2000);
        {
            let mut previews = self
                .inner
                .approval_previews
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if previews.len() >= 256 {
                previews.clear();
            }
            previews.insert(
                prompt_id.clone(),
                (preview_command.clone(), card.description.clone()),
            );
        }
        let mut actions = Vec::new();
        let mut push_action = |raw: &str, title: &str, style: Option<&str>| {
            let data = json!({
                "hermes_action": raw,
                "session_key": card.session_key.as_str(),
                "request_id": card.request_id.as_str(),
                "prompt_id": prompt_id.as_str(),
            });
            let mut action = json!({
                "type": "Action.Execute",
                "title": title,
                "verb": "hermes_card",
                "data": data,
            });
            if let Some(style) = style {
                action["style"] = json!(style);
            }
            actions.push(action);
        };
        if card.allow_once {
            push_action("approve_once", "✅ Approve once", Some("positive"));
        }
        if card.allow_session && !card.smart_denied {
            push_action("approve_session", "✅ Approve session", Some("positive"));
        }
        if card.allow_permanent && !card.smart_denied {
            push_action("approve_always", "✅ Always allow", Some("positive"));
        }
        push_action("deny", "❌ Deny", Some("destructive"));
        let blocks = approval_body_blocks(
            &preview_command,
            card.description.as_deref(),
            true,
            card.smart_denied,
            None,
            Some(card.timeout),
        );
        let card_json = adaptive_card(blocks, actions);
        let _ = metadata;
        let activity = json!({
            "type": "message",
            "attachments": [{
                "contentType": "application/vnd.microsoft.card.adaptive",
                "content": card_json,
            }],
        });
        match self
            .inner
            .post_activity(chat_id, reqwest::Method::POST, None, &activity, false)
            .await
        {
            Ok(payload) => {
                let id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
                if let Some(id) = id.as_deref() {
                    self.inner.remember_sent(Some(id));
                    if !card.request_id.is_empty() {
                        let mut cards = self
                            .inner
                            .approval_cards
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if cards.len() >= 256 {
                            cards.clear();
                        }
                        cards.insert(
                            card.request_id.clone(),
                            (chat_id.to_owned(), id.to_owned(), card_json),
                        );
                    }
                }
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Send a Teams Adaptive Card clarify prompt with one execute action per choice.
    pub async fn send_clarify_card(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        if choices.is_empty() {
            return self
                .send(chat_id, &format!("❓ {question}"), None, metadata)
                .await;
        }
        let mut actions = Vec::new();
        for (index, choice) in choices.iter().enumerate() {
            let label = truncate_chars(&selected_choice_label(choice), 60);
            actions.push(json!({
                "type": "Action.Execute",
                "title": label,
                "verb": "hermes_card",
                "data": {
                    "hermes_action": "clarify_choice",
                    "clarify_id": clarify_id,
                    "session_key": session_key,
                    "choice_index": index,
                    "choice": choice,
                },
            }));
        }
        actions.push(json!({
            "type": "Action.Execute",
            "title": "✏️ Other",
            "verb": "hermes_card",
            "data": {
                "hermes_action": "clarify_other",
                "clarify_id": clarify_id,
                "session_key": session_key,
            },
        }));
        let blocks = vec![json!({
            "type": "TextBlock",
            "text": format!("❓ {question}"),
            "wrap": true,
            "weight": "Bolder",
        })];
        let card_json = adaptive_card(blocks, actions);
        let activity = json!({
            "type": "message",
            "attachments": [{
                "contentType": "application/vnd.microsoft.card.adaptive",
                "content": card_json,
            }],
        });
        match self
            .inner
            .post_activity(chat_id, reqwest::Method::POST, None, &activity, false)
            .await
        {
            Ok(payload) => {
                let id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
                if let Some(id) = id.as_deref() {
                    self.inner.remember_sent(Some(id));
                }
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn retire_approval_card_inner(&self, request_id: &str, notice: &str) {
        let Some((chat_id, message_id, mut card)) = self
            .inner
            .approval_cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(request_id)
        else {
            return;
        };
        if let Some(blocks) = card.get_mut("body").and_then(Value::as_array_mut) {
            blocks.push(json!({
                "type": "TextBlock",
                "text": notice,
                "wrap": true,
                "weight": "Bolder",
            }));
        }
        if let Some(object) = card.as_object_mut() {
            object.remove("actions");
        }
        let activity = json!({
            "type": "message",
            "attachments": [{
                "contentType": "application/vnd.microsoft.card.adaptive",
                "content": card,
            }],
        });
        let _ = self
            .inner
            .post_activity(
                &chat_id,
                reqwest::Method::PUT,
                Some(&message_id),
                &activity,
                false,
            )
            .await;
    }

    async fn media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let inner = &*self.inner;
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let (content_url, mime, filename) =
            if location.starts_with("http://") || location.starts_with("https://") {
                let policy = FetchPolicy {
                    allow_private: inner.config.allow_private_urls,
                    max_bytes: inner.config.max_media_bytes,
                    proxy_platform_env: Some("TEAMS_PROXY"),
                    configured_proxy: inner
                        .platform_config
                        .extra
                        .get("proxy_url")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    ..FetchPolicy::default()
                };
                if let Err(error) = media::validate_fetch_url(location, &policy).await {
                    return SendResult::failed(error, SendErrorKind::Forbidden);
                }
                let filename = attachment
                    .file_name
                    .clone()
                    .or_else(|| {
                        location
                            .split('?')
                            .next()
                            .and_then(|url| url.rsplit('/').next())
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "attachment.bin".to_owned());
                let mime = attachment
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| mime_for_filename(&filename).to_owned());
                (location.to_owned(), mime, filename)
            } else {
                let path_text = location.strip_prefix("file://").unwrap_or(location);
                let path = Path::new(path_text);
                if !path.is_file() {
                    return SendResult::failed(
                        format!("File not found: {path_text}"),
                        SendErrorKind::NotFound,
                    );
                }
                if let Some(policy) = &inner.media_policy {
                    let now = now_seconds();
                    if policy.validate(path_text, now).is_none() {
                        return SendResult::failed(
                            format!("media delivery blocked by policy: {path_text}"),
                            SendErrorKind::Forbidden,
                        );
                    }
                }
                let Ok(metadata) = std::fs::metadata(path) else {
                    return SendResult::failed(
                        format!("Cannot read file {path_text}"),
                        SendErrorKind::Unknown,
                    );
                };
                if metadata.len() > inner.config.max_media_bytes {
                    return SendResult::failed(
                        format!(
                            "media too large ({} > {} bytes)",
                            metadata.len(),
                            inner.config.max_media_bytes
                        ),
                        SendErrorKind::TooLong,
                    );
                }
                let Ok(bytes) = std::fs::read(path) else {
                    return SendResult::failed(
                        format!("Cannot read file {path_text}"),
                        SendErrorKind::Unknown,
                    );
                };
                let filename = attachment
                    .file_name
                    .clone()
                    .or_else(|| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "attachment.bin".to_owned());
                let mime = attachment
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| mime_for_filename(&filename).to_owned());
                (
                    format!("data:{mime};base64,{}", base64_encode(&bytes)),
                    mime,
                    filename,
                )
            };
        let mut activity = serde_json::Map::new();
        activity.insert("type".to_owned(), json!("message"));
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            activity.insert("text".to_owned(), json!(caption));
        }
        activity.insert(
            "attachments".to_owned(),
            json!([{
                "contentType": mime,
                "contentUrl": content_url,
                "name": filename,
            }]),
        );
        match inner
            .post_activity(
                chat_id,
                reqwest::Method::POST,
                reply_to,
                &Value::Object(activity),
                false,
            )
            .await
        {
            Ok(payload) => {
                let id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
                inner.remember_sent(id.as_deref());
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }
}

const APPROVAL_ACTION_CHOICES: [(&str, &str, &str); 4] = [
    ("approve_once", "once", "✅ Approved once"),
    ("approve_session", "session", "✅ Approved for session"),
    ("approve_always", "always", "✅ Approved permanently"),
    ("deny", "deny", "❌ Denied"),
];

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn approval_body_blocks(
    command: &str,
    description: Option<&str>,
    always: bool,
    smart_denied: bool,
    notice: Option<&str>,
    timeout: Option<Duration>,
) -> Vec<Value> {
    let mut blocks = Vec::new();
    if !command.trim().is_empty() || always {
        blocks.push(json!({
            "type": "TextBlock",
            "text": "⚠️ Approval required",
            "wrap": true,
            "weight": "Bolder",
        }));
        blocks.push(json!({
            "type": "TextBlock",
            "text": format!("```\n{command}\n```"),
            "wrap": true,
        }));
    }
    if let Some(description) = description.filter(|value| !value.trim().is_empty()) {
        blocks.push(json!({
            "type": "TextBlock",
            "text": format!("Reason: {description}"),
            "wrap": true,
            "isSubtle": true,
        }));
    }
    if smart_denied {
        blocks.push(json!({
            "type": "TextBlock",
            "text": "This approval covers one operation only.",
            "wrap": true,
        }));
    }
    if let Some(timeout) = timeout {
        blocks.push(json!({
            "type": "TextBlock",
            "text": format!("Expires in {}", crate::approval::format_approval_window(timeout)),
            "wrap": true,
            "isSubtle": true,
        }));
    }
    if let Some(notice) = notice.filter(|value| !value.trim().is_empty()) {
        blocks.push(json!({
            "type": "TextBlock",
            "text": notice,
            "wrap": true,
            "weight": "Bolder",
        }));
    }
    blocks
}

fn adaptive_card(blocks: Vec<Value>, actions: Vec<Value>) -> Value {
    let mut card = json!({
        "type": "AdaptiveCard",
        "version": "1.4",
        "body": blocks,
    });
    if !actions.is_empty() {
        card["actions"] = Value::Array(actions);
    }
    card
}

fn invoke_message_response(text: &str) -> Value {
    json!({
        "statusCode": 200,
        "type": "application/vnd.microsoft.activity.message",
        "value": text,
    })
}

fn invoke_card_response(card: &Value) -> Value {
    json!({
        "statusCode": 200,
        "value": card,
    })
}

fn card_action_authorized(inner: &Inner, actor_id: &str) -> Result<(), String> {
    let allow_all = inner
        .env_value("TEAMS_ALLOW_ALL_USERS")
        .or_else(|| {
            inner
                .platform_config
                .extra
                .get("allow_all_users")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
    if allow_all {
        return Ok(());
    }
    let allowed = inner
        .env_value("TEAMS_ALLOWED_USERS")
        .or_else(|| {
            inner
                .platform_config
                .extra
                .get("allowed_users")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if allowed.trim().is_empty() {
        return Err(
            "Card actions are disabled until TEAMS_ALLOWED_USERS or TEAMS_ALLOW_ALL_USERS is configured."
                .to_owned(),
        );
    }
    let entries = crate::authz::allow_set(&allowed);
    if entries
        .iter()
        .any(|entry| entry == "*" || entry == actor_id.trim())
    {
        Ok(())
    } else {
        Err("You are not authorized to answer this prompt.".to_owned())
    }
}

async fn handle_card_invoke(inner: &Arc<Inner>, activity: &Value) -> Value {
    let name = activity.get("name").and_then(Value::as_str).unwrap_or("");
    if !name.is_empty() && name != "adaptiveCard/action" {
        return invoke_message_response("This Teams card action is not supported by this gateway.");
    }
    let actor_id = activity
        .pointer("/from/aadObjectId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| activity.pointer("/from/id").and_then(Value::as_str))
        .unwrap_or("");
    if let Err(message) = card_action_authorized(inner, actor_id) {
        return invoke_message_response(&message);
    }
    let data = activity
        .pointer("/value/action/data")
        .or_else(|| activity.pointer("/value/data"))
        .cloned()
        .unwrap_or(Value::Null);
    let action = data
        .get("hermes_action")
        .and_then(Value::as_str)
        .unwrap_or("");
    if action.starts_with("approve_") || action == "deny" {
        let Some((_, choice, label)) = APPROVAL_ACTION_CHOICES
            .iter()
            .find(|(raw, _, _)| *raw == action)
            .copied()
        else {
            return invoke_message_response("Unknown approval action.");
        };
        let session_key = data
            .get("session_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let request_id = data.get("request_id").and_then(Value::as_str).unwrap_or("");
        if session_key.is_empty() || request_id.is_empty() {
            return invoke_message_response("Unknown approval action.");
        }
        let Some(prompt_choice) = crate::approval::prompt_choice(choice).map(|(_, c)| c) else {
            return invoke_message_response("Unknown approval action.");
        };
        let registry = inner
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(registry) = registry else {
            return invoke_message_response("Approval prompt is unavailable.");
        };
        let preview = inner
            .approval_previews
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(data.get("prompt_id").and_then(Value::as_str).unwrap_or(""))
            .unwrap_or_else(|| {
                (
                    data.get("cmd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    data.get("desc")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                )
            });
        match registry.resolve_request_for_actor(request_id, prompt_choice, actor_id, &[], true) {
            Err(refusal) => invoke_message_response(&refusal.text()),
            Ok(None) => {
                let mut blocks = approval_body_blocks(
                    &preview.0,
                    preview.1.as_deref(),
                    true,
                    false,
                    Some("This approval prompt has expired."),
                    None,
                );
                if blocks.is_empty() {
                    blocks.push(json!({
                        "type": "TextBlock",
                        "text": "This approval prompt has expired.",
                        "wrap": true,
                    }));
                }
                invoke_card_response(&adaptive_card(blocks, Vec::new()))
            }
            Ok(Some(_pending)) => {
                inner
                    .approval_cards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(request_id);
                let blocks = approval_body_blocks(
                    &preview.0,
                    preview.1.as_deref(),
                    true,
                    false,
                    Some(label),
                    None,
                );
                invoke_card_response(&adaptive_card(blocks, Vec::new()))
            }
        }
    } else if action == "clarify_choice" || action == "clarify_other" {
        let clarify_id = data.get("clarify_id").and_then(Value::as_str).unwrap_or("");
        if clarify_id.is_empty() {
            return invoke_message_response("This question has expired.");
        }
        let registry = inner
            .clarify_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(registry) = registry else {
            return invoke_message_response("Clarify prompt is unavailable.");
        };
        let Some(pending) = registry.get_pending(clarify_id) else {
            return invoke_message_response("This question has expired.");
        };
        if action == "clarify_other" {
            match registry.mark_awaiting_text_from_actor(clarify_id, actor_id, &[], true) {
                Ok(true) => {
                    return invoke_message_response("Reply with your answer as the next message.");
                }
                Ok(false) => return invoke_message_response("This question has expired."),
                Err(refusal) => return invoke_message_response(&refusal.text()),
            }
        }
        let choices = pending.choices.clone().unwrap_or_default();
        let selected = if let Some(index) = data
            .get("choice_index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
        {
            let Some(choice) = choices.get(index) else {
                return invoke_message_response("Invalid selection.");
            };
            selected_choice_label(choice)
        } else {
            let choice = data
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if choices.is_empty()
                || !choices.iter().any(|candidate| {
                    candidate == &choice
                        || selected_choice_label(candidate) == selected_choice_label(&choice)
                })
            {
                return invoke_message_response("Invalid selection.");
            }
            selected_choice_label(&choice)
        };
        match registry.resolve_from_actor(clarify_id, &selected, actor_id, &[], true) {
            Err(refusal) => invoke_message_response(&refusal.text()),
            Ok(false) => invoke_message_response("This question has already been answered."),
            Ok(true) => {
                let blocks = vec![
                    json!({
                        "type": "TextBlock",
                        "text": format!("❓ {}", pending.question),
                        "wrap": true,
                        "weight": "Bolder",
                    }),
                    json!({
                        "type": "TextBlock",
                        "text": format!("✅ Answered: {selected}"),
                        "wrap": true,
                    }),
                ];
                invoke_card_response(&adaptive_card(blocks, Vec::new()))
            }
        }
    } else {
        invoke_message_response("Unknown card action.")
    }
}

fn selected_choice_label(choice: &str) -> String {
    crate::clarify::strip_recommended(choice).trim().to_owned()
}

struct WebhookState {
    inner: Arc<Inner>,
    inbound: InboundSender,
}

async fn health_handler(State(state): State<Arc<WebhookState>>) -> Response {
    axum::Json(json!({
        "status": "ok",
        "platform": "teams",
        "webhook_path": WEBHOOK_PATH,
        "client_id": state.inner.config.client_id,
    }))
    .into_response()
}

async fn messages_handler(
    State(state): State<Arc<WebhookState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > WEBHOOK_MAX_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response();
    }
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let token = authorization
        .strip_prefix("Bearer ")
        .or_else(|| authorization.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let Some(token) = token else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    if let Err(error) = state.inner.verifier.verify(token).await {
        eprintln!("[teams] rejected webhook: {error}");
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    let activity: Value = match serde_json::from_slice(&body) {
        Ok(value @ Value::Object(_)) => value,
        _ => return (StatusCode::BAD_REQUEST, "invalid JSON").into_response(),
    };
    if activity.get("type").and_then(Value::as_str) == Some("invoke") {
        let response = handle_card_invoke(&state.inner, &activity).await;
        return (StatusCode::OK, axum::Json(response)).into_response();
    }
    if let Some(event) = state.inner.normalize_activity(&activity).await
        && state.inbound.send(event).await.is_err()
    {
        // The router shut down; still acknowledge the webhook.
    }
    StatusCode::OK.into_response()
}

#[async_trait]
impl Platform for TeamsPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("teams")
    }

    fn attach_approval_registry(&self, registry: Arc<crate::approval::ApprovalRegistry>) {
        *self
            .inner
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn attach_clarify_registry(&self, registry: Arc<crate::clarify::ClarifyRegistry>) {
        *self
            .inner
            .clarify_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn renders_approval_buttons(&self) -> bool {
        true
    }

    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_approval_card(chat_id, card, metadata).await
    }

    async fn retire_approval_card(&self, request_id: &str, notice: &str) {
        self.retire_approval_card_inner(request_id, notice).await;
    }

    fn renders_clarify_buttons(&self) -> bool {
        true
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        _multi_select: bool,
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_clarify_card(
            chat_id,
            question,
            choices,
            clarify_id,
            session_key,
            metadata,
        )
        .await
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: false,
            supports_typing: true,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: true,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let host = self
            .inner
            .config
            .host
            .as_deref()
            .filter(|host| !host.trim().is_empty())
            .unwrap_or("0.0.0.0");
        let listener = TcpListener::bind((host, self.inner.config.port))
            .await
            .with_context(|| {
                format!(
                    "bind the Teams webhook on {host}:{}",
                    self.inner.config.port
                )
            })?;
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        *self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        let _ = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let listener = match listener {
            Some(listener) => listener,
            None => {
                let host = self
                    .inner
                    .config
                    .host
                    .as_deref()
                    .filter(|host| !host.trim().is_empty())
                    .unwrap_or("0.0.0.0");
                TcpListener::bind((host, self.inner.config.port))
                    .await
                    .context("bind the Teams webhook")?
            }
        };
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let state = Arc::new(WebhookState {
            inner: Arc::clone(&self.inner),
            inbound,
        });
        let app = Router::new()
            .route(WEBHOOK_PATH, post(messages_handler))
            .route("/health", get(health_handler))
            .with_state(state)
            .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY_BYTES + 1));
        let combined = CancellationToken::new();
        {
            let combined = combined.clone();
            let shutdown = shutdown.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = shutdown.cancelled() => combined.cancel(),
                    () = stop.cancelled() => combined.cancel(),
                }
            });
        }
        axum::serve(listener, app)
            .with_graceful_shutdown(combined.cancelled_owned())
            .await
            .context("Teams webhook server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            return SendResult::ok(None);
        }
        let inner = &*self.inner;
        let chunks =
            chunk_markdown_message_with(content, inner.config.max_message_length.max(1), |text| {
                text.chars().count()
            });
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let activity = json!({
                "type": "message",
                "text": chunk,
                "textFormat": "markdown",
            });
            let reply = if index == 0 { reply_to } else { None };
            match inner
                .post_activity(chat_id, reqwest::Method::POST, reply, &activity, true)
                .await
            {
                Ok(payload) => {
                    let id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
                    inner.remember_sent(id.as_deref());
                    if let Some(id) = id
                        && let Some(previous) = last_id.replace(id)
                    {
                        continuation.push(previous);
                    }
                }
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    failed.mark_partial_delivery(index, chunks.len());
                    return failed;
                }
            }
        }
        if continuation.is_empty() {
            SendResult::ok(last_id)
        } else {
            SendResult {
                success: true,
                message_id: last_id,
                continuation_message_ids: continuation,
                ..SendResult::default()
            }
        }
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        let activity = json!({
            "type": "message",
            "text": content,
            "textFormat": "markdown",
        });
        match self
            .inner
            .post_activity(
                chat_id,
                reqwest::Method::PUT,
                Some(message_id),
                &activity,
                false,
            )
            .await
        {
            Ok(payload) => SendResult::ok(
                payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some(message_id.to_owned())),
            ),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        self.inner
            .post_activity(
                chat_id,
                reqwest::Method::DELETE,
                Some(message_id),
                &json!({}),
                false,
            )
            .await
            .is_ok()
    }

    async fn send_draft(
        &self,
        chat_id: &str,
        draft_id: i64,
        content: &str,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let key = (chat_id.to_owned(), draft_id);
        let existing = self
            .inner
            .draft_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let activity = json!({
            "type": "message",
            "text": content,
            "textFormat": "markdown",
        });
        if let Some(message_id) = existing {
            match self
                .inner
                .post_activity(
                    chat_id,
                    reqwest::Method::PUT,
                    Some(&message_id),
                    &activity,
                    false,
                )
                .await
            {
                Ok(payload) => {
                    let id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or(message_id);
                    self.inner.remember_sent(Some(&id));
                    return SendResult::ok(Some(id));
                }
                Err(error) if error.status == 404 => {
                    self.inner
                        .draft_messages
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&key);
                }
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    return failed;
                }
            }
        }
        match self
            .inner
            .post_activity(chat_id, reqwest::Method::POST, None, &activity, true)
            .await
        {
            Ok(payload) => {
                let id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
                if let Some(id) = id.clone() {
                    self.inner.remember_sent(Some(&id));
                    let mut drafts = self
                        .inner
                        .draft_messages
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if drafts.len() >= 64 {
                        drafts.clear();
                    }
                    drafts.insert(key, id);
                }
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let _ = self
            .inner
            .post_activity(
                chat_id,
                reqwest::Method::POST,
                None,
                &json!({"type": "typing"}),
                false,
            )
            .await;
        Ok(())
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.media_with(chat_id, attachment, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.media_with(chat_id, attachment, caption, reply_to, metadata)
            .await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let kind = self
            .inner
            .conv_types
            .lock()
            .ok()
            .and_then(|types| types.get(chat_id).cloned())
            .unwrap_or_else(|| "unknown".to_owned());
        json!({"name": chat_id, "type": kind, "chat_id": chat_id})
    }
}

/// Registry entry: enabled with `TEAMS_CLIENT_ID`, `TEAMS_CLIENT_SECRET` and `TEAMS_TENANT_ID`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "teams",
        "Microsoft Teams",
        PlatformSource::Builtin,
        &["TEAMS_CLIENT_ID", "TEAMS_CLIENT_SECRET", "TEAMS_TENANT_ID"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = TeamsConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[teams] client_id, client_secret and tenant_id are required");
                return None;
            }
            match TeamsPlatform::new(parsed) {
                Ok(mut platform) => {
                    platform = platform.with_extra(config.extra.clone());
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[teams] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
