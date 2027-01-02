//! Google Chat adapter, ported from upstream `plugins/platforms/google_chat/{adapter,cards}.py`.
//!
//! Inbound is an authenticated HTTP callback endpoint: Google-signed OIDC bearer tokens are
//! verified against Google JWKS (or an injected [`GoogleChatTokenVerifier`]), the expected
//! service-account email and audience are enforced, and Workspace Add-ons / native Chat API /
//! relay-flat envelopes normalize into [`MessageEvent`]s (DM main-flow vs side-thread tracking,
//! group threads, slash commands, dedup, attachment download with Google-host/SSRF checks and
//! profile media caching). Outbound uses the Chat REST API with a service-account JWT bearer
//! token (or injected token provider), Markdown-to-Chat formatting, 4000-character chunking,
//! `messages.create`/`patch`/`delete`, Cards v2 rendering and text/URL media fallback.
//!
//! Remaining gaps: Cloud Pub/Sub pull inbound (HTTP callback mode is implemented), per-user OAuth
//! `media.upload` native attachments, interactive card clicks/approval prompts, visible typing
//! markers, and persisted thread-count / bot-id caches.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use ring::rand::SystemRandom;
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents,
};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::codec::{base64_decode, base64_url_safe_no_pad};
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

type AuthzEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub const MAX_MESSAGE_LENGTH: usize = 4000;
pub const DEFAULT_PORT: u16 = 8091;
pub const DEFAULT_WEBHOOK_PATH: &str = "/api/platforms/google_chat/events";
pub const WEBHOOK_MAX_BODY_BYTES: usize = 1024 * 1024;
pub const DEFAULT_API_BASE_URL: &str = "https://chat.googleapis.com/v1";
pub const DEFAULT_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;
const CHAT_SCOPES: &str =
    "https://www.googleapis.com/auth/chat.bot https://www.googleapis.com/auth/pubsub";
const DEDUP_LIMIT: usize = 2000;
const JWKS_TTL_SECONDS: u64 = 300;
const RETRY_MAX_ATTEMPTS: usize = 3;
const RETRYABLE_HTTP_STATUSES: [u16; 4] = [500, 502, 503, 504];
const TRUSTED_ATTACHMENT_HOSTS: [&str; 8] = [
    "googleapis.com",
    "chat.google.com",
    "drive.google.com",
    "docs.google.com",
    "lh3.googleusercontent.com",
    "lh4.googleusercontent.com",
    "lh5.googleusercontent.com",
    "lh6.googleusercontent.com",
];

/// Authorization env names declared by upstream `google_chat/adapter.py` registration.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("GOOGLE_CHAT_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("GOOGLE_CHAT_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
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
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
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
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env(env_name).map_or(default, |text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }),
    }
}

#[derive(Debug, Clone)]
pub struct GoogleChatConfig {
    pub project_id: String,
    pub subscription_name: String,
    pub http_events_url: String,
    pub http_events_audience: String,
    pub http_events_service_account_email: String,
    pub service_account_json: String,
    pub api_base_url: String,
    pub jwks_url: String,
    pub host: String,
    pub port: u16,
    pub webhook_path: String,
    pub max_message_length: usize,
    pub max_attachment_bytes: u64,
    pub retry_base_delay_ms: u64,
    pub max_retries: usize,
    pub allow_private_urls: bool,
}

impl Default for GoogleChatConfig {
    fn default() -> Self {
        Self {
            project_id: String::new(),
            subscription_name: String::new(),
            http_events_url: String::new(),
            http_events_audience: String::new(),
            http_events_service_account_email: String::new(),
            service_account_json: String::new(),
            api_base_url: DEFAULT_API_BASE_URL.to_owned(),
            jwks_url: DEFAULT_JWKS_URL.to_owned(),
            host: "0.0.0.0".to_owned(),
            port: DEFAULT_PORT,
            webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
            max_message_length: MAX_MESSAGE_LENGTH,
            max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            retry_base_delay_ms: 1000,
            max_retries: RETRY_MAX_ATTEMPTS,
            allow_private_urls: false,
        }
    }
}

impl GoogleChatConfig {
    /// Parse `platforms.google_chat` extra with `GOOGLE_CHAT_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let project_id = extra_text(extra, "project_id", "GOOGLE_CHAT_PROJECT_ID", env)
            .or_else(|| {
                env("GOOGLE_CLOUD_PROJECT")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_default();
        let subscription_name = extra_text(
            extra,
            "subscription_name",
            "GOOGLE_CHAT_SUBSCRIPTION_NAME",
            env,
        )
        .or_else(|| {
            env("GOOGLE_CHAT_SUBSCRIPTION")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default();
        let http_events_url =
            extra_text(extra, "http_events_url", "GOOGLE_CHAT_HTTP_EVENTS_URL", env)
                .unwrap_or_default();
        let http_events_audience = extra_text(
            extra,
            "http_events_audience",
            "GOOGLE_CHAT_HTTP_EVENTS_AUDIENCE",
            env,
        )
        .unwrap_or_else(|| http_events_url.clone());
        let http_events_service_account_email = extra_text(
            extra,
            "http_events_service_account_email",
            "GOOGLE_CHAT_HTTP_EVENTS_SERVICE_ACCOUNT_EMAIL",
            env,
        )
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
        let service_account_json = extra_text(
            extra,
            "service_account_json",
            "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON",
            env,
        )
        .or_else(|| {
            env("GOOGLE_APPLICATION_CREDENTIALS")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default();
        let api_base_url = extra_text(extra, "api_base_url", "GOOGLE_CHAT_API_BASE_URL", env)
            .or_else(|| extra_text(extra, "chat_api_base_url", "GOOGLE_CHAT_API_BASE_URL", env))
            .unwrap_or_else(|| defaults.api_base_url.clone());
        let jwks_url = extra_text(extra, "jwks_url", "GOOGLE_CHAT_JWKS_URL", env)
            .unwrap_or_else(|| defaults.jwks_url.clone());
        let host = extra_text(extra, "host", "GOOGLE_CHAT_WEBHOOK_HOST", env)
            .or_else(|| extra_text(extra, "webhook_host", "GOOGLE_CHAT_WEBHOOK_HOST", env))
            .unwrap_or_else(|| defaults.host.clone());
        let port = extra_text(extra, "port", "GOOGLE_CHAT_WEBHOOK_PORT", env)
            .or_else(|| extra_text(extra, "webhook_port", "GOOGLE_CHAT_PORT", env))
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let webhook_path = extra_text(extra, "webhook_path", "GOOGLE_CHAT_WEBHOOK_PATH", env)
            .map(|path| {
                if path.starts_with('/') {
                    path
                } else {
                    format!("/{path}")
                }
            })
            .unwrap_or_else(|| defaults.webhook_path.clone());
        let max_message_length = extra_text(
            extra,
            "max_message_length",
            "GOOGLE_CHAT_MAX_MESSAGE_LENGTH",
            env,
        )
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(defaults.max_message_length, |value| {
            value.clamp(1, MAX_MESSAGE_LENGTH)
        });
        let max_attachment_bytes = extra_text(
            extra,
            "max_attachment_bytes",
            "GOOGLE_CHAT_MAX_ATTACHMENT_BYTES",
            env,
        )
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(defaults.max_attachment_bytes)
        .max(1);
        let retry_base_delay_ms = extra_text(
            extra,
            "retry_base_delay_ms",
            "GOOGLE_CHAT_RETRY_BASE_DELAY_MS",
            env,
        )
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(defaults.retry_base_delay_ms);
        let max_retries = extra_text(extra, "max_retries", "GOOGLE_CHAT_MAX_RETRIES", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .map_or(defaults.max_retries, |value| value.clamp(1, 10));
        Self {
            project_id,
            subscription_name,
            http_events_url,
            http_events_audience,
            http_events_service_account_email,
            service_account_json,
            api_base_url: api_base_url.trim().trim_end_matches('/').to_owned(),
            jwks_url,
            host,
            port,
            webhook_path,
            max_message_length,
            max_attachment_bytes,
            retry_base_delay_ms,
            max_retries,
            allow_private_urls: extra_bool(
                extra,
                "allow_private_urls",
                "GOOGLE_CHAT_ALLOW_PRIVATE_URLS",
                defaults.allow_private_urls,
                env,
            ),
        }
    }

    pub fn inbound_configured(&self) -> bool {
        !self.http_events_url.trim().is_empty()
            || (!self.project_id.trim().is_empty() && !self.subscription_name.trim().is_empty())
    }

    pub fn has_credentials(&self) -> bool {
        !self.service_account_json.trim().is_empty()
    }

    pub fn configured(&self) -> bool {
        self.inbound_configured() && self.has_credentials()
    }

    /// Validate inbound configuration (`upstream _validate_config`). Returns the project id and
    /// optional subscription path.
    pub fn validate(&self) -> std::result::Result<(String, Option<String>), String> {
        static SUBSCRIPTION: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^projects/(?P<project>[^/]+)/subscriptions/(?P<sub>[^/]+)$").unwrap()
        });
        let project_id = self.project_id.trim();
        let subscription = self.subscription_name.trim();
        let http_events_url = self.http_events_url.trim();
        if !subscription.is_empty() {
            let Some(captures) = SUBSCRIPTION.captures(subscription) else {
                return Err(
                    "GOOGLE_CHAT_SUBSCRIPTION_NAME must match 'projects/<project>/subscriptions/<sub>'."
                        .to_owned(),
                );
            };
            let subscription_project = captures.name("project").map_or("", |m| m.as_str());
            if !project_id.is_empty() && subscription_project != project_id {
                return Err(
                    "project_id in GOOGLE_CHAT_PROJECT_ID does not match the project embedded in GOOGLE_CHAT_SUBSCRIPTION_NAME."
                        .to_owned(),
                );
            }
            return Ok((
                if project_id.is_empty() {
                    subscription_project.to_owned()
                } else {
                    project_id.to_owned()
                },
                Some(subscription.to_owned()),
            ));
        }
        if !http_events_url.is_empty() {
            let parsed = reqwest::Url::parse(http_events_url)
                .map_err(|_| "GOOGLE_CHAT_HTTP_EVENTS_URL is not a valid URL.".to_owned())?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("GOOGLE_CHAT_HTTP_EVENTS_URL must be http(s).".to_owned());
            }
            return Ok((project_id.to_owned(), None));
        }
        if project_id.is_empty() {
            return Err("GOOGLE_CHAT_PROJECT_ID (or GOOGLE_CLOUD_PROJECT) is not set.".to_owned());
        }
        Err("GOOGLE_CHAT_SUBSCRIPTION_NAME (or GOOGLE_CHAT_SUBSCRIPTION) is not set. Set GOOGLE_CHAT_HTTP_EVENTS_URL for HTTP callback mode.".to_owned())
    }
}

// ── Markdown formatting / chunking (upstream cards.py + adapter.py) ─────────

fn stash_placeholder(values: &mut Vec<String>, value: String) -> String {
    let key = format!("\u{0}GC{}\u{0}", values.len());
    values.push(value);
    key
}

fn is_invisible_tofu(character: char) -> bool {
    matches!(
        character,
        '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2060}'
            | '\u{feff}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{e0100}'..='\u{e01ef}'
    )
}

/// Convert standard Markdown to Google Chat's dialect (see upstream `cards.format_message`).
pub fn format_message(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let mut placeholders: Vec<String> = Vec::new();
    let mut text = content.to_owned();
    let fence = Regex::new(r"(?s)```(?:[^\n]*\n)?.*?```").unwrap();
    let mut replaced = String::new();
    let mut last = 0usize;
    for captures in fence.find_iter(&text) {
        replaced.push_str(&text[last..captures.start()]);
        replaced.push_str(&stash_placeholder(
            &mut placeholders,
            captures.as_str().to_owned(),
        ));
        last = captures.end();
    }
    replaced.push_str(&text[last..]);
    text = replaced;
    let inline = Regex::new(r"`[^`]+`").unwrap();
    let mut replaced = String::new();
    let mut last = 0usize;
    for captures in inline.find_iter(&text) {
        replaced.push_str(&text[last..captures.start()]);
        replaced.push_str(&stash_placeholder(
            &mut placeholders,
            captures.as_str().to_owned(),
        ));
        last = captures.end();
    }
    replaced.push_str(&text[last..]);
    text = replaced;
    let header = Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap();
    let mut replaced = String::new();
    let mut last = 0usize;
    for captures in header.captures_iter(&text) {
        let whole = captures.get(0).unwrap();
        replaced.push_str(&text[last..whole.start()]);
        let title = captures.get(1).map_or("", |m| m.as_str()).trim();
        replaced.push_str(&stash_placeholder(&mut placeholders, format!("*{title}*")));
        last = whole.end();
    }
    replaced.push_str(&text[last..]);
    text = replaced;
    for (pattern, render) in [(r"\*\*\*(.+?)\*\*\*", 0usize), (r"\*\*(.+?)\*\*", 1usize)] {
        let regex = Regex::new(pattern).unwrap();
        let mut replaced = String::new();
        let mut last = 0usize;
        for captures in regex.captures_iter(&text) {
            let whole = captures.get(0).unwrap();
            let inner = captures.get(1).map_or("", |m| m.as_str());
            replaced.push_str(&text[last..whole.start()]);
            let value = if render == 0 {
                format!("*_{inner}_*")
            } else {
                format!("*{inner}*")
            };
            replaced.push_str(&stash_placeholder(&mut placeholders, value));
            last = whole.end();
        }
        replaced.push_str(&text[last..]);
        text = replaced;
    }
    let link = Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap();
    let mut replaced = String::new();
    let mut last = 0usize;
    for captures in link.captures_iter(&text) {
        let whole = captures.get(0).unwrap();
        replaced.push_str(&text[last..whole.start()]);
        let label = captures.get(1).map_or("", |m| m.as_str());
        let url = captures.get(2).map_or("", |m| m.as_str());
        replaced.push_str(&stash_placeholder(
            &mut placeholders,
            format!("<{url}|{label}>"),
        ));
        last = whole.end();
    }
    replaced.push_str(&text[last..]);
    text = replaced;
    text = text
        .chars()
        .filter(|character| !is_invisible_tofu(*character))
        .collect();
    let double_space = Regex::new(r"  +").unwrap();
    text = double_space.replace_all(&text, " ").into_owned();
    for (index, value) in placeholders.iter().enumerate() {
        let key = format!("\u{0}GC{index}\u{0}");
        text = text.replace(&key, value);
    }
    text
}

/// Split formatted text into chunks of at most `max_length` characters, preferring a newline
/// past the midpoint (upstream `_chunk_text`).
pub fn chunk_text(text: &str, max_length: usize) -> Vec<String> {
    let max_length = max_length.max(1);
    let mut chunks = Vec::new();
    let mut remaining = text.to_owned();
    while !remaining.is_empty() {
        let characters: Vec<char> = remaining.chars().collect();
        if characters.len() <= max_length {
            chunks.push(remaining);
            break;
        }
        let mut cut = max_length;
        for index in (0..max_length).rev() {
            if characters[index] == '\n' {
                cut = index;
                break;
            }
        }
        if cut < max_length / 2 {
            cut = max_length;
        }
        chunks.push(characters[..cut].iter().collect());
        remaining = characters[cut..]
            .iter()
            .collect::<String>()
            .trim_start()
            .to_owned();
    }
    chunks
}

// ── Cards v2 rendering (upstream cards.py) ──────────────────────────────────

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Null) | None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn required_str(mapping: &Value, key: &str, context: &str) -> std::result::Result<String, String> {
    let value = mapping.get(key);
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        Err(format!("{context}.{key} is required"))
    } else {
        Ok(text)
    }
}

fn copy_optional(destination: &mut Map<String, Value>, source: &Value, keys: &[(&str, &str)]) {
    for (source_key, destination_key) in keys {
        if truthy(source.get(*source_key))
            && let Some(value) = source.get(*source_key)
        {
            destination.insert(
                (*destination_key).to_owned(),
                Value::String(value_to_string(value)),
            );
        }
    }
}

fn required_list(
    mapping: &Value,
    key: &str,
    error: &str,
) -> std::result::Result<Vec<Value>, String> {
    match mapping.get(key).and_then(Value::as_array) {
        Some(items) if !items.is_empty() => Ok(items.clone()),
        _ => Err(error.to_owned()),
    }
}

fn button_to_chat(button: &Value) -> std::result::Result<Value, String> {
    let text = required_str(button, "text", "button")?;
    let action = required_str(button, "action", "button")?;
    let parameters = match button.get("parameters") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => return Err("button.parameters must be an object".to_owned()),
    };
    let mut keys: Vec<String> = parameters
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    let values: Vec<Value> = keys
        .iter()
        .map(|key| {
            json!({
                "key": key,
                "value": value_to_string(parameters.get(key).unwrap_or(&Value::Null)),
            })
        })
        .collect();
    Ok(json!({
        "text": text,
        "onClick": {"action": {"function": action, "parameters": values}},
    }))
}

fn widget_to_chat(widget: &Value) -> std::result::Result<Value, String> {
    let Some(object) = widget.as_object() else {
        return Err("card widgets must be objects".to_owned());
    };
    let widget_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match widget_type {
        "text" | "text_paragraph" => Ok(json!({
            "textParagraph": {"text": format_message(&required_str(widget, "text", "widget")?)},
        })),
        "decorated_text" => {
            let mut decorated = Map::new();
            decorated.insert(
                "text".to_owned(),
                json!(format_message(&required_str(widget, "text", "widget")?)),
            );
            decorated.insert(
                "wrapText".to_owned(),
                json!(
                    widget
                        .get("wrap_text")
                        .map(|value| truthy(Some(value)))
                        .unwrap_or(true)
                ),
            );
            copy_optional(
                &mut decorated,
                widget,
                &[("top_label", "topLabel"), ("bottom_label", "bottomLabel")],
            );
            Ok(json!({"decoratedText": decorated}))
        }
        "buttons" | "button_list" => {
            let buttons = required_list(
                widget,
                "buttons",
                "button widgets require at least one button",
            )?;
            let rendered: Vec<Value> = buttons
                .iter()
                .map(button_to_chat)
                .collect::<std::result::Result<_, _>>()?;
            Ok(json!({"buttonList": {"buttons": rendered}}))
        }
        "selection" | "selection_input" => {
            let name = required_str(widget, "name", "widget")?;
            let items = required_list(
                widget,
                "items",
                "selection widgets require at least one item",
            )?;
            let mut rendered_items = Vec::new();
            for item in &items {
                if !item.is_object() {
                    return Err("selection items must be objects".to_owned());
                }
                rendered_items.push(json!({
                    "text": required_str(item, "text", "selection item")?,
                    "value": required_str(item, "value", "selection item")?,
                    "selected": item.get("selected").map(|value| truthy(Some(value))).unwrap_or(false),
                }));
            }
            let label = widget
                .get("label")
                .filter(|value| truthy(Some(value)))
                .map(value_to_string)
                .unwrap_or_else(|| name.clone());
            let selection_type = widget
                .get("selection_type")
                .and_then(Value::as_str)
                .unwrap_or("CHECK_BOX");
            Ok(json!({
                "selectionInput": {
                    "name": name,
                    "label": label,
                    "type": selection_type,
                    "items": rendered_items,
                },
            }))
        }
        "image" => {
            let mut image = Map::new();
            image.insert(
                "imageUrl".to_owned(),
                json!(required_str(widget, "image_url", "widget")?),
            );
            copy_optional(&mut image, widget, &[("alt_text", "altText")]);
            Ok(json!({"image": image}))
        }
        "divider" => Ok(json!({"divider": {}})),
        other => Err(format!(
            "unsupported widget type: {}",
            if other.is_empty() { "<missing>" } else { other }
        )),
    }
}

fn header_to_chat(header: &Value) -> std::result::Result<Value, String> {
    if !header.is_object() {
        return Err("card.header must be an object".to_owned());
    }
    let mut rendered = Map::new();
    rendered.insert(
        "title".to_owned(),
        json!(required_str(header, "title", "card.header")?),
    );
    copy_optional(&mut rendered, header, &[("subtitle", "subtitle")]);
    if truthy(header.get("image_url")) {
        rendered.insert(
            "imageUrl".to_owned(),
            json!(value_to_string(header.get("image_url").unwrap())),
        );
        rendered.insert(
            "imageType".to_owned(),
            json!(
                header
                    .get("image_type")
                    .filter(|value| truthy(Some(value)))
                    .map(value_to_string)
                    .unwrap_or_else(|| "SQUARE".to_owned())
            ),
        );
    }
    copy_optional(&mut rendered, header, &[("image_alt_text", "imageAltText")]);
    Ok(Value::Object(rendered))
}

/// Convert a declarative card spec to a Google Chat Cards v2 entry (`{"cardId", "card"}`).
pub fn card_spec_to_cards_v2(card_spec: &Value) -> std::result::Result<Value, String> {
    if !card_spec.is_object() {
        return Err("card must be an object".to_owned());
    }
    let raw_sections = required_list(
        card_spec,
        "sections",
        "card.sections must contain at least one section",
    )?;
    let mut sections = Vec::new();
    for section in &raw_sections {
        if !section.is_object() {
            return Err("card sections must be objects".to_owned());
        }
        let widgets = required_list(
            section,
            "widgets",
            "card section widgets must contain at least one widget",
        )?;
        let rendered_widgets: Vec<Value> = widgets
            .iter()
            .map(widget_to_chat)
            .collect::<std::result::Result<_, _>>()?;
        let mut rendered = Map::new();
        rendered.insert("widgets".to_owned(), Value::Array(rendered_widgets));
        copy_optional(&mut rendered, section, &[("header", "header")]);
        sections.push(Value::Object(rendered));
    }
    let mut card = Map::new();
    card.insert("sections".to_owned(), Value::Array(sections));
    if let Some(header) = card_spec.get("header").filter(|value| truthy(Some(value))) {
        card.insert("header".to_owned(), header_to_chat(header)?);
    }
    let card_id = card_spec
        .get("card_id")
        .filter(|value| truthy(Some(value)))
        .map(value_to_string)
        .unwrap_or_else(|| "hermes-card".to_owned());
    Ok(json!({"cardId": card_id, "card": card}))
}

// ── Token verification / provisioning ──────────────────────────────────────

#[async_trait]
pub trait GoogleChatTokenVerifier: Send + Sync {
    async fn verify(&self, token: &str) -> std::result::Result<Value, String>;
}

#[derive(Clone)]
struct JwkKey {
    n: Vec<u8>,
    e: Vec<u8>,
}

struct DefaultGoogleVerifier {
    client: reqwest::Client,
    jwks_url: String,
    audience: String,
    keys: Mutex<HashMap<String, JwkKey>>,
    fetched_at: Mutex<Option<Instant>>,
}

impl DefaultGoogleVerifier {
    fn new(client: reqwest::Client, jwks_url: String, audience: String) -> Self {
        Self {
            client,
            jwks_url,
            audience,
            keys: Mutex::default(),
            fetched_at: Mutex::default(),
        }
    }

    async fn refresh_keys(&self) -> std::result::Result<(), String> {
        let response = self
            .client
            .get(&self.jwks_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| format!("fetch Google signing keys: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Google signing keys returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|error| format!("parse Google signing keys: {error}"))?;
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
            if let Some(alg) = key.get("alg").and_then(Value::as_str)
                && alg != "RS256"
            {
                continue;
            }
            let Some(kid) = key.get("kid").and_then(Value::as_str) else {
                continue;
            };
            let Some(n) = key
                .get("n")
                .and_then(Value::as_str)
                .and_then(|raw| base64_decode(raw).ok())
            else {
                continue;
            };
            let Some(e) = key
                .get("e")
                .and_then(Value::as_str)
                .and_then(|raw| base64_decode(raw).ok())
            else {
                continue;
            };
            parsed.insert(kid.to_owned(), JwkKey { n, e });
        }
        if parsed.is_empty() {
            return Err("Google signing keys response had no RSA keys".to_owned());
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
impl GoogleChatTokenVerifier for DefaultGoogleVerifier {
    async fn verify(&self, token: &str) -> std::result::Result<Value, String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err("malformed JWT".to_owned());
        }
        let header: Value = serde_json::from_slice(
            &base64_decode(parts[0]).map_err(|_| "invalid JWT header encoding".to_owned())?,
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
        let claims: Value = serde_json::from_slice(
            &base64_decode(parts[1]).map_err(|_| "invalid JWT payload encoding".to_owned())?,
        )
        .map_err(|_| "invalid JWT payload JSON".to_owned())?;
        let signature =
            base64_decode(parts[2]).map_err(|_| "invalid JWT signature encoding".to_owned())?;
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
            .is_none_or(|at| at.elapsed() > Duration::from_secs(JWKS_TTL_SECONDS));
        let key = match key {
            Some(key) if !stale => key,
            _ => {
                self.refresh_keys().await?;
                self.keys
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&kid)
                    .cloned()
                    .ok_or_else(|| "JWT kid not found in Google signing keys".to_owned())?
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
            .unwrap_or_default()
            .trim_end_matches('/');
        if !matches!(
            issuer,
            "https://accounts.google.com" | "accounts.google.com"
        ) {
            return Err("JWT issuer is not Google".to_owned());
        }
        let audience_ok = match claims.get("aud") {
            Some(Value::String(aud)) => aud == &self.audience,
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str() == Some(self.audience.as_str())),
            _ => false,
        };
        if !audience_ok || self.audience.is_empty() {
            return Err("JWT audience does not match the Google Chat events audience".to_owned());
        }
        Ok(claims)
    }
}

#[async_trait]
pub trait GoogleChatTokenProvider: Send + Sync {
    async fn token(&self) -> std::result::Result<String, String>;

    fn configured(&self) -> std::result::Result<(), String> {
        Ok(())
    }
}

struct StaticTokenProvider(String);

#[async_trait]
impl GoogleChatTokenProvider for StaticTokenProvider {
    async fn token(&self) -> std::result::Result<String, String> {
        Ok(self.0.clone())
    }
}

struct ErrorTokenProvider(String);

#[async_trait]
impl GoogleChatTokenProvider for ErrorTokenProvider {
    async fn token(&self) -> std::result::Result<String, String> {
        Err(self.0.clone())
    }

    fn configured(&self) -> std::result::Result<(), String> {
        Err(self.0.clone())
    }
}

fn decode_private_key_pem(pem: &str) -> std::result::Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    base64_decode(&body).map_err(|_| "Google service-account private_key is invalid".to_owned())
}

pub fn sign_service_account_jwt(
    client_email: &str,
    private_key_pem: &str,
    token_uri: &str,
    key_id: Option<&str>,
    scope: &str,
    now: i64,
) -> std::result::Result<String, String> {
    let header = if let Some(kid) = key_id {
        json!({"alg": "RS256", "typ": "JWT", "kid": kid})
    } else {
        json!({"alg": "RS256", "typ": "JWT"})
    };
    let claims = json!({
        "iss": client_email,
        "scope": scope,
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let header_b64 = base64_url_safe_no_pad(header.to_string().as_bytes());
    let claims_b64 = base64_url_safe_no_pad(claims.to_string().as_bytes());
    let signing_input = format!("{header_b64}.{claims_b64}");
    let der = decode_private_key_pem(private_key_pem)?;
    let pkcs1 = private_key_pem.contains("BEGIN RSA PRIVATE KEY");
    let key_pair = if pkcs1 {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    }
    .map_err(|_| "Google service-account private_key is invalid".to_owned())?;
    let rng = SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| "Google service-account JWT signing failed".to_owned())?;
    Ok(format!(
        "{signing_input}.{}",
        base64_url_safe_no_pad(&signature)
    ))
}

struct ServiceAccountTokenProvider {
    client: reqwest::Client,
    client_email: String,
    private_key_pem: String,
    private_key_id: Option<String>,
    token_uri: String,
    cache: tokio::sync::Mutex<Option<(String, Instant)>>,
}

fn validate_token_uri(raw: &str, allow_private: bool) -> std::result::Result<String, String> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|_| "invalid token_uri".to_owned())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("token_uri must be http(s)".to_owned());
        }
        return Ok(parsed.to_string());
    }
    if parsed.scheme() != "https"
        || parsed.port().is_some_and(|port| port != 443)
        || !(host == "oauth2.googleapis.com"
            || host == "accounts.google.com"
            || host.ends_with(".googleapis.com"))
    {
        return Err("token_uri must be a Google OAuth endpoint".to_owned());
    }
    Ok(parsed.to_string())
}

impl ServiceAccountTokenProvider {
    fn load(source: &str, allow_private: bool) -> std::result::Result<Self, String> {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return Err("No Service Account credentials configured. Set GOOGLE_CHAT_SERVICE_ACCOUNT_JSON or GOOGLE_APPLICATION_CREDENTIALS.".to_owned());
        }
        let raw = if trimmed.starts_with('{') {
            trimmed.to_owned()
        } else {
            let path = Path::new(trimmed);
            if !path.exists() {
                return Err("Service Account JSON file not found at configured path.".to_owned());
            }
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("Could not read Service Account JSON: {error}"))?;
            text.trim_start_matches('\u{feff}').to_owned()
        };
        let value: Value = serde_json::from_str(&raw).map_err(|error| {
            if trimmed.starts_with('{') {
                format!("Inline SA JSON is not valid JSON: {error}")
            } else {
                format!("Service Account JSON file is not valid JSON: {error}")
            }
        })?;
        let client_email = value
            .get("client_email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Service Account JSON is missing client_email".to_owned())?
            .to_owned();
        let private_key_pem = value
            .get("private_key")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "Service Account JSON is missing private_key".to_owned())?
            .to_owned();
        let token_uri = value
            .get("token_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_TOKEN_URI);
        let token_uri = validate_token_uri(token_uri, allow_private)?;
        let private_key_id = value
            .get("private_key_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| format!("build Google token HTTP client: {error}"))?;
        Ok(Self {
            client,
            client_email,
            private_key_pem,
            private_key_id,
            token_uri,
            cache: tokio::sync::Mutex::new(None),
        })
    }
}

#[async_trait]
impl GoogleChatTokenProvider for ServiceAccountTokenProvider {
    async fn token(&self) -> std::result::Result<String, String> {
        let mut guard = self.cache.lock().await;
        if let Some((token, expires_at)) = guard.as_ref()
            && *expires_at > Instant::now() + Duration::from_secs(60)
        {
            return Ok(token.clone());
        }
        let started = Instant::now();
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs()),
        )
        .unwrap_or(0);
        let assertion = sign_service_account_jwt(
            &self.client_email,
            &self.private_key_pem,
            &self.token_uri,
            self.private_key_id.as_deref(),
            CHAT_SCOPES,
            now,
        )?;
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ];
        let response = self
            .client
            .post(&self.token_uri)
            .form(&form)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| format!("Google token request failed: {error}"))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = payload
                .get("error_description")
                .or_else(|| payload.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(format!(
                "Google token request returned HTTP {status}: {message}"
            ));
        }
        let token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "Google token response missing access_token".to_owned())?
            .to_owned();
        let expires_in = payload
            .get("expires_in")
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
            })
            .unwrap_or(3600.0)
            .max(1.0);
        let expires_at = started + Duration::from_secs_f64(expires_in);
        *guard = Some((token.clone(), expires_at));
        Ok(token)
    }
}

fn default_token_provider(config: &GoogleChatConfig) -> Arc<dyn GoogleChatTokenProvider> {
    if config.service_account_json.trim().is_empty() {
        return Arc::new(ErrorTokenProvider(
            "No Service Account credentials configured. Set GOOGLE_CHAT_SERVICE_ACCOUNT_JSON or GOOGLE_APPLICATION_CREDENTIALS.".to_owned(),
        ));
    }
    match ServiceAccountTokenProvider::load(&config.service_account_json, config.allow_private_urls)
    {
        Ok(provider) => Arc::new(provider),
        Err(error) => Arc::new(ErrorTokenProvider(error)),
    }
}

fn validate_api_base_url(raw: &str, allow_private: bool) -> std::result::Result<String, String> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|_| "invalid Google Chat API base URL".to_owned())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Google Chat API base URL must be http(s)".to_owned());
        }
        return Ok(parsed.as_str().trim_end_matches('/').to_owned());
    }
    if parsed.scheme() != "https"
        || parsed.port().is_some_and(|port| port != 443)
        || !(host == "chat.googleapis.com" || host.ends_with(".googleapis.com"))
    {
        return Err("Google Chat API base URL must be chat.googleapis.com".to_owned());
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn validate_jwks_url(raw: &str, allow_private: bool) -> std::result::Result<String, String> {
    let parsed =
        reqwest::Url::parse(raw.trim()).map_err(|_| "invalid Google JWKS URL".to_owned())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if allow_private {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Google JWKS URL must be http(s)".to_owned());
        }
        return Ok(parsed.to_string());
    }
    if parsed.scheme() != "https"
        || parsed.port().is_some_and(|port| port != 443)
        || !(host == "www.googleapis.com"
            || host == "googleapis.com"
            || host.ends_with(".googleapis.com"))
    {
        return Err("Google JWKS URL must be a googleapis.com https URL".to_owned());
    }
    Ok(parsed.to_string())
}

/// Whether `url` is an https URL on a Google-owned attachment host.
pub fn is_google_owned_host(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    TRUSTED_ATTACHMENT_HOSTS
        .iter()
        .any(|trusted| host == *trusted || host.ends_with(&format!(".{trusted}")))
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

fn mime_for_message_type(mime: &str) -> MessageType {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        MessageType::Photo
    } else if mime.starts_with("audio/") {
        MessageType::Audio
    } else if mime.starts_with("video/") {
        MessageType::Video
    } else {
        MessageType::Document
    }
}

static CHAT_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:spaces|users)/[A-Za-z0-9_-]+$").unwrap());
static THREAD_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^spaces/[A-Za-z0-9_-]+/threads/[A-Za-z0-9_-]+$").unwrap());
static MESSAGE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^spaces/[A-Za-z0-9_-]+/messages/[A-Za-z0-9_-]+$").unwrap());

fn valid_chat_id(chat_id: &str) -> bool {
    CHAT_ID_RE.is_match(chat_id)
}

fn valid_thread_id(thread_id: &str) -> bool {
    THREAD_ID_RE.is_match(thread_id)
}

fn valid_message_id(message_id: &str) -> bool {
    MESSAGE_ID_RE.is_match(message_id)
}

// ── Event extraction / normalization ────────────────────────────────────────

/// Extract `(message, space, format_name)` from the three upstream envelope shapes.
pub fn extract_message_payload(
    envelope: &Value,
    ce_type: &str,
) -> Option<(Value, Value, &'static str)> {
    let _ = ce_type;
    if let Some(payload) = envelope.pointer("/chat/messagePayload")
        && payload.is_object()
    {
        let message = payload
            .get("message")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let space = payload
            .get("space")
            .cloned()
            .or_else(|| message.get("space").cloned())
            .unwrap_or_else(|| json!({}));
        return Some((message, space, "workspace_addons"));
    }
    if let Some(message) = envelope.get("message").filter(|value| value.is_object()) {
        if envelope.get("type").and_then(Value::as_str) != Some("MESSAGE") {
            return None;
        }
        let space = envelope
            .get("space")
            .cloned()
            .or_else(|| message.get("space").cloned())
            .unwrap_or_else(|| json!({}));
        return Some((message.clone(), space, "native_chat_api"));
    }
    if envelope.get("event_type").is_some() || envelope.get("sender_email").is_some() {
        if envelope
            .get("event_type")
            .and_then(Value::as_str)
            .unwrap_or("MESSAGE")
            != "MESSAGE"
        {
            return None;
        }
        let sender_email = envelope
            .get("sender_email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let text = envelope
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let raw_sender_type = envelope
            .get("sender_type")
            .and_then(Value::as_str)
            .unwrap_or("HUMAN")
            .trim()
            .to_ascii_uppercase();
        let sender_type = if raw_sender_type == "BOT" {
            "BOT"
        } else {
            "HUMAN"
        };
        let surrogate = format!(
            "users/relay-{}",
            if sender_email.is_empty() {
                "unknown".to_owned()
            } else {
                sender_email.replace('@', "_at_").replace('.', "_")
            }
        );
        let display = envelope
            .get("sender_display_name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if sender_email.is_empty() {
                    "Unknown".to_owned()
                } else {
                    sender_email.to_owned()
                }
            });
        let mut message = json!({
            "name": envelope.get("message_name").and_then(Value::as_str).unwrap_or(""),
            "sender": {
                "name": surrogate,
                "email": sender_email,
                "displayName": display,
                "type": sender_type,
            },
            "text": text,
            "argumentText": text,
        });
        if let Some(thread) = envelope
            .get("thread_name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            message["thread"] = json!({"name": thread});
        }
        let space = json!({
            "name": envelope.get("space_name").and_then(Value::as_str).unwrap_or(""),
            "spaceType": envelope
                .get("space_type")
                .and_then(Value::as_str)
                .unwrap_or("SPACE"),
        });
        return Some((message, space, "relay_flat"));
    }
    None
}

struct SeenMessages {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenMessages {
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

/// Google Chat REST failure mapped to a gateway [`SendErrorKind`].
#[derive(Debug, Clone)]
struct GoogleChatError {
    status: u16,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for GoogleChatError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            formatter.write_str(&self.message)
        } else {
            write!(formatter, "HTTP {}: {}", self.status, self.message)
        }
    }
}

impl GoogleChatError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            message: message.into(),
            retry_after: None,
        }
    }

    fn kind(&self) -> SendErrorKind {
        match self.status {
            0 => SendErrorKind::Transient,
            400 | 422 => SendErrorKind::BadFormat,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            413 => SendErrorKind::TooLong,
            429 => SendErrorKind::RateLimited,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }

    fn retryable(&self) -> bool {
        self.status == 0 || self.status == 429 || RETRYABLE_HTTP_STATUSES.contains(&self.status)
    }
}

struct Inner {
    config: GoogleChatConfig,
    platform_config: PlatformConfig,
    client: reqwest::Client,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    authz_env: Option<AuthzEnv>,
    verifier: Arc<dyn GoogleChatTokenVerifier>,
    token_provider: Arc<dyn GoogleChatTokenProvider>,
    thread_counts: Mutex<HashMap<(String, String), u32>>,
    last_inbound_thread: Mutex<HashMap<String, String>>,
    bot_user_id: Mutex<Option<String>>,
    seen: Mutex<SeenMessages>,
    approval_registry: Mutex<Option<Arc<crate::approval::ApprovalRegistry>>>,
    clarify_registry: Mutex<Option<Arc<crate::clarify::ClarifyRegistry>>>,
    approval_cards: Mutex<HashMap<String, (String, String)>>,
    clarify_cards: Mutex<HashMap<String, (String, String)>>,
    draft_messages: Mutex<HashMap<(String, i64), String>>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
    connected: Mutex<bool>,
}

impl Inner {
    fn env_value(&self, name: &str) -> Option<String> {
        match &self.authz_env {
            Some(env) => env(name),
            None => hermes_config::credentials::get(name),
        }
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

    fn api_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.config.api_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    fn next_thread_count(&self, chat_id: &str, thread_name: &str) -> u32 {
        let mut map = self
            .thread_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = map
            .entry((chat_id.to_owned(), thread_name.to_owned()))
            .or_insert(0);
        let previous = *slot;
        *slot += 1;
        previous
    }

    fn track_outbound_thread(&self, chat_id: &str, response: &Value) {
        let thread_name = response
            .get("thread")
            .and_then(|thread| thread.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        if let Some(thread_name) = thread_name {
            let mut map = self
                .thread_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *map.entry((chat_id.to_owned(), thread_name.to_owned()))
                .or_insert(0) += 1;
        }
    }

    fn resolve_thread_id(
        &self,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
        chat_id: Option<&str>,
    ) -> Option<String> {
        if let Some(metadata) = metadata {
            for key in ["thread_id", "thread_name", "thread_ts"] {
                if let Some(value) = metadata.get(key)
                    && truthy(Some(value))
                {
                    return Some(value_to_string(value));
                }
            }
        }
        if let Some(reply_to) = reply_to
            && reply_to.contains("/threads/")
            && !reply_to.contains("/messages/")
        {
            return Some(reply_to.to_owned());
        }
        if metadata.is_some_and(|metadata| truthy(metadata.get("job_id"))) {
            return None;
        }
        chat_id.and_then(|chat_id| {
            self.last_inbound_thread
                .lock()
                .ok()
                .and_then(|map| map.get(chat_id).cloned())
        })
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) {
        *self
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), message.into(), retryable));
    }

    async fn bearer_token(&self) -> std::result::Result<String, GoogleChatError> {
        self.inner_token_provider()
            .token()
            .await
            .map_err(GoogleChatError::transport)
    }

    fn inner_token_provider(&self) -> &Arc<dyn GoogleChatTokenProvider> {
        &self.token_provider
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        url: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> std::result::Result<Value, GoogleChatError> {
        let attempts = self.config.max_retries.max(1);
        let mut last_error = GoogleChatError::transport("request not attempted");
        for attempt in 0..attempts {
            let token = self.bearer_token().await?;
            let mut request = self
                .client
                .request(method.clone(), url)
                .bearer_auth(token)
                .timeout(Duration::from_secs(30));
            if !query.is_empty() {
                request = request.query(query);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let result = async {
                let response = request.send().await.map_err(|error| {
                    if error.is_timeout() {
                        GoogleChatError::transport("Google Chat request timed out")
                    } else {
                        GoogleChatError::transport(format!("Google Chat request failed: {error}"))
                    }
                })?;
                let status = response.status().as_u16();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<f64>().ok());
                let text = response.text().await.unwrap_or_default();
                let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if (200..300).contains(&status) {
                    return Ok(payload);
                }
                let message = payload
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| text.chars().take(300).collect());
                Err(GoogleChatError {
                    status,
                    message,
                    retry_after,
                })
            }
            .await;
            match result {
                Ok(payload) => return Ok(payload),
                Err(error) => {
                    let should_retry = error.retryable() && attempt + 1 < attempts;
                    last_error = error;
                    if !should_retry {
                        break;
                    }
                    let multiplier = 1u64 << attempt.min(6);
                    let delay = Duration::from_millis(
                        self.config.retry_base_delay_ms.saturating_mul(multiplier),
                    );
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        Err(last_error)
    }

    async fn create_message(
        &self,
        chat_id: &str,
        body: &Value,
    ) -> std::result::Result<Value, GoogleChatError> {
        if !valid_chat_id(chat_id) {
            return Err(GoogleChatError {
                status: 400,
                message: "chat_id must match 'spaces/<id>' or 'users/<id>'".to_owned(),
                retry_after: None,
            });
        }
        let url = self.api_url(&format!("{chat_id}/messages"));
        let has_thread = body
            .get("thread")
            .and_then(|thread| thread.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty());
        let query = if has_thread {
            vec![(
                "messageReplyOption".to_owned(),
                "REPLY_MESSAGE_FALLBACK_TO_NEW_THREAD".to_owned(),
            )]
        } else {
            Vec::new()
        };
        let response = self
            .request_json(reqwest::Method::POST, &url, &query, Some(body))
            .await?;
        self.track_outbound_thread(chat_id, &response);
        Ok(response)
    }

    async fn patch_message(
        &self,
        message_id: &str,
        body: &Value,
    ) -> std::result::Result<Value, GoogleChatError> {
        if !valid_message_id(message_id) {
            return Err(GoogleChatError {
                status: 400,
                message: "message_id must match 'spaces/<id>/messages/<id>'".to_owned(),
                retry_after: None,
            });
        }
        let update_mask = ["text", "cardsV2"]
            .iter()
            .filter(|key| body.get(**key).is_some())
            .copied()
            .collect::<Vec<_>>()
            .join(",");
        let update_mask = if update_mask.is_empty() {
            "text".to_owned()
        } else {
            update_mask
        };
        let mut patch_body = Map::new();
        for key in ["text", "cardsV2"] {
            if let Some(value) = body.get(key) {
                patch_body.insert(key.to_owned(), value.clone());
            }
        }
        let url = self.api_url(message_id);
        self.request_json(
            reqwest::Method::PATCH,
            &url,
            &[("updateMask".to_owned(), update_mask)],
            Some(&Value::Object(patch_body)),
        )
        .await
    }

    async fn delete_message_api(&self, message_id: &str) -> bool {
        if !valid_message_id(message_id) {
            return false;
        }
        let url = self.api_url(message_id);
        self.request_json(reqwest::Method::DELETE, &url, &[], None)
            .await
            .is_ok()
    }

    fn update_bot_id_from_membership(&self, envelope: &Value) {
        let membership = envelope
            .pointer("/chat/membershipPayload/membership")
            .or_else(|| envelope.get("membership"));
        let member = membership.and_then(|membership| membership.get("member"));
        if let Some(member) = member
            && member.get("type").and_then(Value::as_str) == Some("BOT")
            && let Some(name) = member
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        {
            *self
                .bot_user_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.to_owned());
        }
    }

    async fn handle_event(&self, envelope: &Value, ce_type: &str) -> Option<MessageEvent> {
        let lower_ce = ce_type.to_ascii_lowercase();
        if lower_ce.contains("membership") || envelope.pointer("/chat/membershipPayload").is_some()
        {
            self.update_bot_id_from_membership(envelope);
            return None;
        }
        let envelope_type = envelope
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if envelope_type == "ADDED_TO_SPACE" || envelope_type == "REMOVED_FROM_SPACE" {
            self.update_bot_id_from_membership(envelope);
            return None;
        }
        if lower_ce.contains("widget")
            || lower_ce.contains("card")
            || envelope_type == "CARD_CLICKED"
            || envelope
                .get("event_type")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case("CARD_CLICKED"))
        {
            return None;
        }
        let (msg, space, _format_name) = extract_message_payload(envelope, ce_type)?;
        if msg
            .get("sender")
            .and_then(|sender| sender.get("type"))
            .and_then(Value::as_str)
            == Some("BOT")
        {
            return None;
        }
        let sender_name = msg
            .get("sender")
            .and_then(|sender| sender.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(bot_id) = self.bot_user_id.lock().ok().and_then(|value| value.clone())
            && sender_name == bot_id
        {
            return None;
        }
        let message_name = msg
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        if let Some(name) = message_name.as_deref() {
            let mut seen = self
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert(name) {
                return None;
            }
        }
        let event = self.normalize_event(&msg, &space).await;
        match event {
            Some(event) => Some(event),
            None => {
                if let Some(name) = message_name {
                    let mut seen = self
                        .seen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    seen.set.remove(&name);
                    if let Some(index) = seen.order.iter().position(|item| item == &name) {
                        seen.order.remove(index);
                    }
                }
                None
            }
        }
    }

    async fn normalize_event(&self, msg: &Value, space: &Value) -> Option<MessageEvent> {
        let space_name = space
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| {
                msg.get("space")
                    .and_then(|space| space.get("name"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .to_owned();
        if space_name.is_empty() {
            return None;
        }
        let space_type = space
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| space.get("spaceType").and_then(Value::as_str))
            .unwrap_or("")
            .to_ascii_uppercase();
        let chat_type = if matches!(space_type.as_str(), "DIRECT_MESSAGE" | "DM") {
            ChatType::Dm
        } else {
            ChatType::Group
        };
        let thread_name = msg
            .get("thread")
            .and_then(|thread| thread.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let session_thread_id = if let Some(thread_name) = thread_name.as_deref() {
            let previous = self.next_thread_count(&space_name, thread_name);
            if chat_type == ChatType::Dm {
                let side_thread = previous > 0;
                let mut last = self
                    .last_inbound_thread
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if side_thread {
                    last.insert(space_name.clone(), thread_name.to_owned());
                    Some(thread_name.to_owned())
                } else {
                    last.remove(&space_name);
                    None
                }
            } else {
                let mut last = self
                    .last_inbound_thread
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                last.insert(space_name.clone(), thread_name.to_owned());
                Some(thread_name.to_owned())
            }
        } else {
            None
        };
        let sender = msg.get("sender").cloned().unwrap_or_else(|| json!({}));
        let sender_name = sender
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let sender_email = sender
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let sender_display = sender
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut text = ["argumentText", "text"]
            .iter()
            .find_map(|key| {
                msg.get(*key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or("")
            .trim()
            .to_owned();
        let slash = msg.get("slashCommand").filter(|value| value.is_object());
        let mut message_type = MessageType::Text;
        if let Some(slash) = slash {
            let command_id = slash
                .get("commandId")
                .map(value_to_string)
                .unwrap_or_default();
            let command_id = command_id.trim();
            if !command_id.is_empty() && !text.starts_with('/') {
                text = format!("/cmd_{command_id} {text}").trim().to_owned();
            }
            message_type = MessageType::Command;
        }
        let chat_name = space
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| Some(space_name.clone()));
        let mut source = SessionSource::new(PlatformId::new("google_chat"), space_name.clone());
        source.chat_name = chat_name;
        source.chat_type = chat_type;
        source.user_id = Some(if sender_email.is_empty() {
            sender_name.clone()
        } else {
            sender_email.clone()
        });
        source.user_name = Some(if !sender_display.is_empty() {
            sender_display
        } else if !sender_email.is_empty() {
            sender_email
        } else {
            sender_name
        });
        source.thread_id = session_thread_id.clone();
        let message_id = msg
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        source.message_id = message_id.clone();
        let timestamp = msg
            .get("createTime")
            .and_then(Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|date| date.timestamp_millis() as f64 / 1000.0);
        let mut media = Vec::new();
        let attachments = msg
            .get("attachment")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !attachments.is_empty()
            && self.sender_authorized(&source)
            && let Some(profile) = self.profile.clone()
        {
            for attachment in &attachments {
                if let Some(cached) = self.download_attachment(attachment, &profile).await {
                    media.push(cached);
                }
            }
        }
        if message_type == MessageType::Text && media.is_empty() && !text.is_empty() {
            message_type = MessageType::Text;
        } else if message_type == MessageType::Text && !media.is_empty() && text.is_empty() {
            message_type = media
                .first()
                .map(|item| item.kind)
                .unwrap_or(MessageType::Document);
        }
        Some(MessageEvent {
            text,
            message_type,
            source,
            message_id,
            media,
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp,
            admission_seq: None,
        })
    }

    async fn download_attachment(
        &self,
        attachment: &Value,
        profile: &Path,
    ) -> Option<MediaAttachment> {
        let mime = attachment
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let name = attachment
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let resource_name = attachment
            .pointer("/attachmentDataRef/resourceName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let download_uri = attachment
            .get("downloadUri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let source = attachment
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("");
        if source == "DRIVE_FILE" && resource_name.is_empty() {
            return None;
        }
        let mut bytes: Option<Vec<u8>> = None;
        let mut content_type = mime.clone();
        if !resource_name.is_empty() {
            if resource_name
                .chars()
                .any(|character| character.is_whitespace() || matches!(character, '?' | '#'))
            {
                return None;
            }
            let token = match self.token_provider.token().await {
                Ok(token) => token,
                Err(error) => {
                    eprintln!("[google_chat] attachment token error: {error}");
                    return None;
                }
            };
            let url = self.api_url(&format!(
                "media/{}?alt=media",
                resource_name.trim_start_matches('/')
            ));
            match self
                .client
                .get(&url)
                .bearer_auth(&token)
                .timeout(Duration::from_secs(30))
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {
                    if let Some(header) = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .filter(|value| !value.is_empty())
                        && content_type.is_empty()
                    {
                        content_type = header.to_owned();
                    }
                    match response.bytes().await {
                        Ok(data) => {
                            if data.len() as u64 <= self.config.max_attachment_bytes {
                                bytes = Some(data.to_vec());
                            } else {
                                eprintln!("[google_chat] attachment exceeds max_attachment_bytes");
                            }
                        }
                        Err(error) => eprintln!("[google_chat] attachment read failed: {error}"),
                    }
                }
                Ok(response) => {
                    eprintln!(
                        "[google_chat] media.download failed: HTTP {}",
                        response.status().as_u16()
                    );
                }
                Err(error) => eprintln!("[google_chat] media.download failed: {error}"),
            }
        }
        if bytes.is_none() && !download_uri.is_empty() {
            if !is_google_owned_host(download_uri) {
                eprintln!("[google_chat] rejecting attachment fetch: non-Google host");
                return None;
            }
            let token = match self.token_provider.token().await {
                Ok(token) => token,
                Err(error) => {
                    eprintln!("[google_chat] attachment token error: {error}");
                    return None;
                }
            };
            let authorization = format!("Bearer {token}");
            let headers = [("Authorization", authorization.as_str())];
            let policy = FetchPolicy {
                allow_private: self.config.allow_private_urls,
                fake_ip_ranges: Vec::new(),
                max_bytes: self.config.max_attachment_bytes,
                require_slack_cdn: false,
                max_redirects: 3,
                proxy_platform_env: Some("GOOGLE_CHAT_PROXY"),
                ..FetchPolicy::default()
            };
            match media::fetch_media_with_headers(&self.client, download_uri, &headers, &policy)
                .await
            {
                Ok(fetched) => {
                    if let Some(fetched_type) = fetched.content_type
                        && content_type.is_empty()
                    {
                        content_type = fetched_type;
                    }
                    bytes = Some(fetched.bytes);
                }
                Err(error) => eprintln!("[google_chat] downloadUri fetch failed: {error}"),
            }
        }
        let bytes = bytes?;
        let kind = MediaKind::from_mime(&content_type);
        let extension = media::extension_for_mime(&content_type, ".bin");
        let path = media::cache_media_bytes(profile, kind, &extension, &bytes).ok()?;
        let filename = name
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned);
        Some(MediaAttachment {
            kind: mime_for_message_type(&content_type),
            location: path.to_string_lossy().into_owned(),
            mime_type: (!content_type.is_empty()).then(|| content_type.clone()),
            file_name: filename,
        })
    }
}

struct WebhookState {
    inner: Arc<Inner>,
    inbound: InboundSender,
}

pub struct GoogleChatPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<CancellationToken>>,
}

impl GoogleChatPlatform {
    pub fn new(config: GoogleChatConfig) -> Result<Self> {
        let api_base_url = validate_api_base_url(&config.api_base_url, config.allow_private_urls)
            .map_err(anyhow::Error::msg)?;
        let jwks_url = validate_jwks_url(&config.jwks_url, config.allow_private_urls)
            .map_err(anyhow::Error::msg)?;
        let config = GoogleChatConfig {
            api_base_url,
            jwks_url: jwks_url.clone(),
            ..config
        };
        let client = crate::proxy::client_builder("GOOGLE_CHAT_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Google Chat HTTP client")?;
        let verifier: Arc<dyn GoogleChatTokenVerifier> = Arc::new(DefaultGoogleVerifier::new(
            client.clone(),
            jwks_url,
            config.http_events_audience.clone(),
        ));
        let token_provider = default_token_provider(&config);
        Ok(Self {
            inner: Arc::new(Inner {
                token_provider,
                verifier,
                config,
                platform_config: PlatformConfig::default(),
                client,
                profile: None,
                media_policy: None,
                authz_env: None,
                thread_counts: Mutex::default(),
                last_inbound_thread: Mutex::default(),
                bot_user_id: Mutex::default(),
                seen: Mutex::new(SeenMessages::new()),
                approval_registry: Mutex::default(),
                clarify_registry: Mutex::default(),
                approval_cards: Mutex::default(),
                clarify_cards: Mutex::default(),
                draft_messages: Mutex::default(),
                fatal_error: Mutex::default(),
                connected: Mutex::new(false),
            }),
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    fn inner_mut(&mut self) -> &mut Inner {
        Arc::get_mut(&mut self.inner).expect("adapter is not shared during configuration")
    }

    #[must_use]
    pub fn with_platform_config(mut self, config: PlatformConfig) -> Self {
        if let Some(configured) = config.extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("GOOGLE_CHAT_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            let inner = self.inner_mut();
            inner.verifier = Arc::new(DefaultGoogleVerifier::new(
                client.clone(),
                inner.config.jwks_url.clone(),
                inner.config.http_events_audience.clone(),
            ));
            inner.client = client;
        }
        self.inner_mut().platform_config = config;
        self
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
    pub fn with_env(mut self, env: AuthzEnv) -> Self {
        self.inner_mut().authz_env = Some(env);
        self
    }

    #[must_use]
    pub fn with_verifier(mut self, verifier: Arc<dyn GoogleChatTokenVerifier>) -> Self {
        self.inner_mut().verifier = verifier;
        self
    }

    #[must_use]
    pub fn with_token_provider(mut self, provider: Arc<dyn GoogleChatTokenProvider>) -> Self {
        self.inner_mut().token_provider = provider;
        self
    }

    #[must_use]
    pub fn with_access_token(self, token: impl Into<String>) -> Self {
        self.with_token_provider(Arc::new(StaticTokenProvider(token.into())))
    }

    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.inner_mut().config.api_base_url =
            base_url.into().trim().trim_end_matches('/').to_owned();
        self
    }

    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.inner_mut().config.allow_private_urls = allow;
        self
    }

    #[must_use]
    pub fn with_retry_base_delay_ms(mut self, delay_ms: u64) -> Self {
        self.inner_mut().config.retry_base_delay_ms = delay_ms;
        self
    }

    pub fn config(&self) -> &GoogleChatConfig {
        &self.inner.config
    }

    pub fn validate_config(&self) -> std::result::Result<(String, Option<String>), String> {
        self.inner.config.validate()
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) -> bool {
        self.inner.set_fatal(code, message, retryable);
        false
    }

    /// Normalize one envelope without HTTP (used by tests and HTTP handler).
    pub async fn normalize_envelope(
        &self,
        envelope: &Value,
        ce_type: &str,
    ) -> Option<MessageEvent> {
        self.inner.handle_event(envelope, ce_type).await
    }

    pub async fn verify_http_event_request(
        &self,
        authorization: &str,
    ) -> std::result::Result<(), (StatusCode, &'static str)> {
        if self.inner.config.http_events_audience.trim().is_empty()
            || self
                .inner
                .config
                .http_events_service_account_email
                .trim()
                .is_empty()
        {
            return Err((
                StatusCode::UNAUTHORIZED,
                "google_chat_http_events_not_configured",
            ));
        }
        let token = authorization
            .split_once(' ')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .filter(|token| !token.is_empty());
        let Some(token) = token else {
            return Err((StatusCode::UNAUTHORIZED, "missing_google_bearer"));
        };
        let claims = match self.inner.verifier.verify(token).await {
            Ok(claims) => claims,
            Err(error) => {
                eprintln!("[google_chat] HTTP event bearer verification failed: {error}");
                return Err((StatusCode::UNAUTHORIZED, "invalid_google_bearer"));
            }
        };
        let expected: HashSet<String> = self
            .inner
            .config
            .http_events_service_account_email
            .split(',')
            .map(|item| item.trim().to_ascii_lowercase())
            .filter(|item| !item.is_empty())
            .collect();
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !expected.contains(&email) {
            return Err((StatusCode::FORBIDDEN, "unexpected_google_bearer_identity"));
        }
        Ok(())
    }

    pub async fn send_card(
        &self,
        chat_id: &str,
        card: &Value,
        metadata: Option<&Value>,
    ) -> SendResult {
        if !valid_chat_id(chat_id) {
            return SendResult::failed("invalid Google Chat chat_id", SendErrorKind::BadFormat);
        }
        let thread_id = self.inner.resolve_thread_id(None, metadata, Some(chat_id));
        let mut body = json!({"cardsV2": [card]});
        if let Some(thread_id) = thread_id.filter(|thread| !thread.is_empty()) {
            if !valid_thread_id(&thread_id) {
                return SendResult::failed(
                    "thread_id must match 'spaces/<id>/threads/<id>'",
                    SendErrorKind::BadFormat,
                );
            }
            body["thread"] = json!({"name": thread_id});
        }
        match self.inner.create_message(chat_id, &body).await {
            Ok(response) => SendResult::ok(
                response
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    fn card_action_button(text: &str, function: &str, params: &[(&str, &str)]) -> Value {
        json!({
            "text": text,
            "onClick": {
                "action": {
                    "function": function,
                    "parameters": params
                        .iter()
                        .map(|(key, value)| json!({"key": key, "value": value}))
                        .collect::<Vec<_>>(),
                }
            }
        })
    }

    /// Send a Cards v2 approval prompt bound to a live approval request.
    pub async fn send_approval_card(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        let mut body = format!("⚠️ Approval required\n\n{}", card.command);
        if let Some(description) = card
            .description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            body.push_str("\n\n");
            body.push_str(description);
        }
        let mut buttons = Vec::new();
        if card.allow_once || card.allow_session || card.allow_permanent {
            buttons.push(Self::card_action_button(
                "Approve",
                "hermes_approval",
                &[
                    ("request_id", card.request_id.as_str()),
                    ("choice", "approve"),
                    ("session_key", card.session_key.as_str()),
                ],
            ));
        }
        buttons.push(Self::card_action_button(
            "Deny",
            "hermes_approval",
            &[
                ("request_id", card.request_id.as_str()),
                ("choice", "deny"),
                ("session_key", card.session_key.as_str()),
            ],
        ));
        let rendered = json!({
            "cardId": format!("approval-{}", card.request_id),
            "card": {
                "sections": [{
                    "widgets": [
                        {"textParagraph": {"text": format_message(&body)}},
                        {"buttonList": {"buttons": buttons}},
                    ]
                }]
            },
        });
        let result = self.send_card(chat_id, &rendered, metadata).await;
        if result.success
            && let Some(message_id) = result.message_id.clone()
        {
            self.inner
                .approval_cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(card.request_id.clone(), (chat_id.to_owned(), message_id));
        }
        result
    }

    /// Send a Cards v2 clarify prompt with one button per choice plus Other.
    pub async fn send_clarify_card(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let choices_list: Vec<String> = choices
            .iter()
            .map(|choice| choice.trim().to_owned())
            .filter(|choice| !choice.is_empty())
            .take(10)
            .collect();
        let numbered = choices_list.len() > 24
            || choices_list
                .iter()
                .any(|choice| choice.chars().count() > 24);
        let body = format!(
            "❓ {question}\n\n{}",
            choices_list
                .iter()
                .enumerate()
                .map(|(index, choice)| format!("{}. {choice}", index + 1))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let mut buttons = Vec::new();
        for (index, choice) in choices_list.iter().enumerate() {
            let label = if numbered {
                (index + 1).to_string()
            } else {
                choice.clone()
            };
            buttons.push(Self::card_action_button(
                &label,
                "hermes_clarify",
                &[
                    ("clarify_id", clarify_id),
                    ("choice", &index.to_string()),
                    ("session_key", ""),
                ],
            ));
        }
        buttons.push(Self::card_action_button(
            "Other",
            "hermes_clarify",
            &[("clarify_id", clarify_id), ("choice", "__other__")],
        ));
        let rendered = json!({
            "cardId": format!("clarify-{clarify_id}"),
            "card": {
                "sections": [{
                    "widgets": [
                        {"textParagraph": {"text": format_message(&body)}},
                        {"buttonList": {"buttons": buttons}},
                    ]
                }]
            },
        });
        let result = self.send_card(chat_id, &rendered, metadata).await;
        if result.success
            && let Some(message_id) = result.message_id.clone()
        {
            self.inner
                .clarify_cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(clarify_id.to_owned(), (chat_id.to_owned(), message_id));
        }
        result
    }

    /// Handle a `CARD_CLICKED` action envelope (approval/clarify callbacks), returning the
    /// synchronous Chat response JSON. Unsupported or unauthorized actions fail closed.
    pub async fn handle_card_action(&self, envelope: &Value) -> Value {
        handle_card_action(&self.inner, envelope).await
    }

    pub async fn send_media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_options(chat_id, attachment, caption, None, None)
            .await
    }

    async fn send_media_options(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            let text = match caption.filter(|caption| !caption.trim().is_empty()) {
                Some(caption) => format!("{caption}\n{location}"),
                None => location.to_owned(),
            };
            return self.send(chat_id, &text, reply_to, metadata).await;
        }
        let path_text = location.strip_prefix("file://").unwrap_or(location);
        let path = Path::new(path_text);
        if !path.is_file() {
            return SendResult::failed(
                format!("file not found: {path_text}"),
                SendErrorKind::NotFound,
            );
        }
        if let Some(policy) = &self.inner.media_policy
            && policy.validate(path_text, now_seconds()).is_none()
        {
            return SendResult::failed(
                format!("media delivery blocked by policy: {path_text}"),
                SendErrorKind::Forbidden,
            );
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment");
        let notice = format!(
            "⚠️ Native attachment delivery unavailable for {filename}.\nGoogle Chat media.upload requires user OAuth — run /setup-files in chat.\nHost path: {path_text}"
        );
        let body = match caption.filter(|caption| !caption.trim().is_empty()) {
            Some(caption) => format!("{caption}\n{notice}"),
            None => notice,
        };
        let _ = self.send(chat_id, &body, reply_to, metadata).await;
        SendResult::failed(
            "google_chat: native attachment requires user OAuth — run /setup-files in chat",
            SendErrorKind::Forbidden,
        )
    }
}

struct CardActionInfo {
    function: String,
    params: HashMap<String, String>,
    email: String,
    space: String,
    message_name: Option<String>,
}

fn action_parameters(action: &Value) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let Some(raw) = action.get("parameters") else {
        return params;
    };
    if let Some(items) = raw.as_array() {
        for item in items {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            let value = item
                .get("value")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_i64().map(|number| number.to_string()))
                        .or_else(|| value.as_bool().map(|flag| flag.to_string()))
                })
                .unwrap_or_default();
            params.insert(key.to_owned(), value);
        }
    } else if let Some(map) = raw.as_object() {
        for (key, value) in map {
            let value = value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_i64().map(|number| number.to_string()))
                .or_else(|| value.as_bool().map(|flag| flag.to_string()))
                .unwrap_or_default();
            params.insert(key.clone(), value);
        }
    }
    params
}

fn card_action_info(envelope: &Value) -> Option<CardActionInfo> {
    let action = envelope
        .get("action")
        .or_else(|| envelope.pointer("/chat/buttonClickedPayload/action"))?;
    let function = action
        .get("actionMethodName")
        .or_else(|| action.get("function"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let params = action_parameters(action);
    let email = envelope
        .pointer("/user/email")
        .or_else(|| envelope.pointer("/chat/user/email"))
        .or_else(|| envelope.get("sender_email"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let space = envelope
        .pointer("/space/name")
        .or_else(|| envelope.pointer("/chat/space/name"))
        .or_else(|| envelope.pointer("/message/space/name"))
        .or_else(|| envelope.pointer("/chat/messagePayload/space/name"))
        .or_else(|| envelope.get("space_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let message_name = envelope
        .pointer("/message/name")
        .or_else(|| envelope.pointer("/chat/messagePayload/message/name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(CardActionInfo {
        function,
        params,
        email,
        space,
        message_name,
    })
}

fn card_actor_authorized(inner: &Inner, email: &str, space: &str) -> bool {
    if email.is_empty() {
        return false;
    }
    let mut source = SessionSource::new(PlatformId::new("google_chat"), space);
    source.chat_type = ChatType::Dm;
    source.user_id = Some(email.to_owned());
    source.user_name = Some(email.to_owned());
    inner.sender_authorized(&source)
}

async fn handle_card_action(inner: &Arc<Inner>, envelope: &Value) -> Value {
    let Some(info) = card_action_info(envelope) else {
        return json!({"text": "Unsupported card action."});
    };
    if !info.function.starts_with("hermes_") {
        return json!({"text": "This card action is not supported by this gateway."});
    }
    if !card_actor_authorized(inner, &info.email, &info.space) {
        return json!({"text": "You are not authorized to answer this prompt."});
    }
    match info.function.as_str() {
        "hermes_approval" => {
            let request_id = info.params.get("request_id").cloned().unwrap_or_default();
            let raw_choice = info.params.get("choice").map(String::as_str).unwrap_or("");
            let mapped = match raw_choice {
                "approve" | "once" => "once",
                "deny" => "deny",
                _ => return json!({"text": "Unknown approval action."}),
            };
            let Some((_, prompt_choice)) = crate::approval::prompt_choice(mapped) else {
                return json!({"text": "Unknown approval action."});
            };
            let registry = inner
                .approval_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let Some(registry) = registry else {
                return json!({"text": "Approval prompt is unavailable."});
            };
            match registry.resolve_request_for_actor(
                &request_id,
                prompt_choice,
                &info.email,
                &[],
                true,
            ) {
                Err(refusal) => json!({"text": refusal.text()}),
                Ok(None) => {
                    inner
                        .approval_cards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&request_id);
                    json!({"text": "This approval prompt has expired."})
                }
                Ok(Some(_)) => {
                    let label = if raw_choice == "deny" {
                        "Denied"
                    } else {
                        "Approved"
                    };
                    let stored = inner
                        .approval_cards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&request_id)
                        .map(|(_, message_id)| message_id)
                        .or(info.message_name);
                    if let Some(message_id) = stored {
                        let _ = inner
                            .patch_message(&message_id, &json!({"text": format!("✅ {label}")}))
                            .await;
                    }
                    json!({"text": format!("✅ {label}")})
                }
            }
        }
        "hermes_clarify" => {
            let clarify_id = info.params.get("clarify_id").cloned().unwrap_or_default();
            let choice = info.params.get("choice").cloned().unwrap_or_default();
            let registry = inner
                .clarify_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let Some(registry) = registry else {
                return json!({"text": "Clarify prompt is unavailable."});
            };
            if choice == "__other__" {
                return match registry.mark_awaiting_text_from_actor(
                    &clarify_id,
                    &info.email,
                    &[],
                    true,
                ) {
                    Ok(true) => json!({"text": "Reply with your answer as the next message."}),
                    Ok(false) => json!({"text": "This question has expired."}),
                    Err(refusal) => json!({"text": refusal.text()}),
                };
            }
            let Some(pending) = registry.get_pending(&clarify_id) else {
                return json!({"text": "This question has expired."});
            };
            let choices = pending.choices.clone().unwrap_or_default();
            let selected = if let Ok(index) = choice.parse::<usize>() {
                choices
                    .get(index)
                    .map(|value| crate::clarify::strip_recommended(value).trim().to_owned())
            } else {
                choices
                    .iter()
                    .find(|candidate| {
                        crate::clarify::strip_recommended(candidate).trim() == choice.trim()
                            || candidate.trim() == choice.trim()
                    })
                    .map(|value| crate::clarify::strip_recommended(value).trim().to_owned())
            };
            let Some(selected) = selected else {
                return json!({"text": "Invalid selection."});
            };
            match registry.resolve_from_actor(&clarify_id, &selected, &info.email, &[], true) {
                Err(refusal) => json!({"text": refusal.text()}),
                Ok(false) => json!({"text": "This question has expired."}),
                Ok(true) => {
                    let stored = inner
                        .clarify_cards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&clarify_id)
                        .map(|(_, message_id)| message_id)
                        .or(info.message_name);
                    if let Some(message_id) = stored {
                        let _ = inner
                            .patch_message(&message_id, &json!({"text": format!("✅ {selected}")}))
                            .await;
                    }
                    json!({"text": format!("✅ {selected}")})
                }
            }
        }
        _ => json!({"text": "Unknown card action."}),
    }
}

async fn health_handler(State(state): State<Arc<WebhookState>>) -> Response {
    axum::Json(json!({
        "status": "ok",
        "platform": "google_chat",
        "webhook_path": state.inner.config.webhook_path,
    }))
    .into_response()
}

async fn events_handler(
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
    let inner = Arc::clone(&state.inner);
    let platform = GoogleChatPlatform {
        inner,
        listener: Mutex::default(),
        bound_addr: Mutex::default(),
        stop: Mutex::default(),
    };
    if let Err((status, code)) = platform.verify_http_event_request(authorization).await {
        return (status, code).into_response();
    }
    let envelope: Value = match serde_json::from_slice(&body) {
        Ok(value @ Value::Object(_)) => value,
        _ => return (StatusCode::BAD_REQUEST, "invalid JSON").into_response(),
    };
    let ce_type = headers
        .get("ce-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if card_action_info(&envelope).is_some() {
        let response = handle_card_action(&state.inner, &envelope).await;
        return axum::Json(response).into_response();
    }
    if let Some(event) = state.inner.handle_event(&envelope, ce_type).await {
        let _ = state.inbound.send(event).await;
    }
    axum::Json(json!({})).into_response()
}

#[async_trait]
impl Platform for GoogleChatPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("google_chat")
    }

    fn attach_approval_registry(
        &self,
        registry: std::sync::Arc<crate::approval::ApprovalRegistry>,
    ) {
        *self
            .inner
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn attach_clarify_registry(&self, registry: std::sync::Arc<crate::clarify::ClarifyRegistry>) {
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
        let stored = self
            .inner
            .approval_cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(request_id);
        if let Some((_, message_id)) = stored
            && !notice.trim().is_empty()
        {
            let _ = self
                .inner
                .patch_message(&message_id, &json!({"text": notice}))
                .await;
        }
    }

    fn renders_clarify_buttons(&self) -> bool {
        true
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        multi_select: bool,
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let _ = session_key;
        if multi_select || choices.is_empty() {
            let text = crate::platform::format_clarify_prompt(question, choices, multi_select);
            return self.send(chat_id, &text, None, metadata).await;
        }
        self.send_clarify_card(chat_id, question, choices, clarify_id, metadata)
            .await
    }

    async fn retire_clarify_card(&self, clarify_id: &str, notice: &str) {
        let stored = self
            .inner
            .clarify_cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(clarify_id);
        if let Some((_, message_id)) = stored
            && !notice.trim().is_empty()
        {
            let _ = self
                .inner
                .patch_message(&message_id, &json!({"text": notice}))
                .await;
        }
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: true,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if let Err(error) = self.inner.config.validate() {
            return Ok(self.set_fatal("config_invalid", error, false));
        }
        if self.inner.config.http_events_url.trim().is_empty() {
            return Ok(self.set_fatal(
                "pubsub_pull_not_supported",
                "Google Chat Cloud Pub/Sub pull inbound is not ported; configure GOOGLE_CHAT_HTTP_EVENTS_URL for HTTP callbacks.",
                false,
            ));
        }
        if let Err(error) = self.inner.token_provider.configured() {
            return Ok(self.set_fatal("credential_error", error, false));
        }
        let host = self.inner.config.host.trim();
        let bind_host = if host.is_empty() { "0.0.0.0" } else { host };
        let listener = TcpListener::bind((bind_host, self.inner.config.port))
            .await
            .with_context(|| {
                format!(
                    "bind the Google Chat webhook on {bind_host}:{}",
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
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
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
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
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
                let host = self.inner.config.host.trim();
                let bind_host = if host.is_empty() { "0.0.0.0" } else { host };
                TcpListener::bind((bind_host, self.inner.config.port))
                    .await
                    .context("bind the Google Chat webhook")?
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
        let path = self.inner.config.webhook_path.clone();
        let app = Router::new()
            .route(&path, post(events_handler))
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
            .context("Google Chat webhook server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let thread_id = self
            .inner
            .resolve_thread_id(reply_to, metadata, Some(chat_id));
        let formatted = format_message(content);
        let chunks = chunk_text(&formatted, self.inner.config.max_message_length.max(1));
        if chunks.is_empty() {
            return SendResult::failed("empty message", SendErrorKind::BadFormat);
        }
        if let Some(thread_id) = thread_id.as_deref()
            && !valid_thread_id(thread_id)
        {
            return SendResult::failed(
                "thread_id must match 'spaces/<id>/threads/<id>'",
                SendErrorKind::BadFormat,
            );
        }
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let mut body = json!({"text": chunk});
            if let Some(thread_id) = thread_id.as_deref() {
                body["thread"] = json!({"name": thread_id});
            }
            match self.inner.create_message(chat_id, &body).await {
                Ok(response) => {
                    let id = response
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(id) = id {
                        if index + 1 < chunks.len() {
                            continuation.push(id.clone());
                        }
                        last_id = Some(id);
                    }
                }
                Err(error) => {
                    if error.status == 403 {
                        self.set_fatal(
                            "chat_forbidden",
                            "Bot lacks access (removed from space or perms revoked)",
                            false,
                        );
                        let mut failed =
                            SendResult::failed(error.to_string(), SendErrorKind::Forbidden);
                        failed.mark_partial_delivery(index, chunks.len());
                        return failed;
                    }
                    if error.status == 404 {
                        let mut failed =
                            SendResult::failed("target not found", SendErrorKind::NotFound);
                        failed.mark_partial_delivery(index, chunks.len());
                        return failed;
                    }
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    failed.continuation_message_ids = continuation;
                    failed.mark_partial_delivery(index, chunks.len());
                    return failed;
                }
            }
        }
        SendResult {
            success: true,
            message_id: last_id,
            continuation_message_ids: continuation,
            ..SendResult::default()
        }
    }

    async fn edit_message(&self, _chat_id: &str, message_id: &str, content: &str) -> SendResult {
        if message_id.trim().is_empty() {
            return SendResult::failed("missing message_id", SendErrorKind::BadFormat);
        }
        let max = self.inner.config.max_message_length.max(1);
        let mut text = content.to_owned();
        if text.chars().count() > max {
            let mut truncated: String = text.chars().take(max.saturating_sub(1)).collect();
            truncated.push('…');
            text = truncated;
        }
        match self
            .inner
            .patch_message(message_id, &json!({"text": text}))
            .await
        {
            Ok(response) => SendResult::ok(
                response
                    .get("name")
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

    async fn delete_message(&self, _chat_id: &str, message_id: &str) -> bool {
        if message_id.trim().is_empty() {
            return false;
        }
        self.inner.delete_message_api(message_id).await
    }

    async fn send_draft(
        &self,
        chat_id: &str,
        draft_id: i64,
        content: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let formatted = format_message(content);
        let max = self.inner.config.max_message_length.max(1);
        let text: String = if formatted.chars().count() > max {
            let mut truncated: String = formatted.chars().take(max.saturating_sub(1)).collect();
            truncated.push('…');
            truncated
        } else {
            formatted
        };
        let key = (chat_id.to_owned(), draft_id);
        let existing = self
            .inner
            .draft_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        if let Some(message_id) = existing {
            match self
                .inner
                .patch_message(&message_id, &json!({"text": text}))
                .await
            {
                Ok(response) => {
                    return SendResult::ok(
                        response
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or(Some(message_id)),
                    );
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
        let thread_id = self.inner.resolve_thread_id(None, metadata, Some(chat_id));
        if let Some(thread_id) = thread_id.as_deref()
            && !valid_thread_id(thread_id)
        {
            return SendResult::failed(
                "thread_id must match 'spaces/<id>/threads/<id>'",
                SendErrorKind::BadFormat,
            );
        }
        let mut body = json!({"text": text});
        if let Some(thread_id) = thread_id {
            body["thread"] = json!({"name": thread_id});
        }
        match self.inner.create_message(chat_id, &body).await {
            Ok(response) => {
                let id = response
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(id) = id.clone() {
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

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_with(chat_id, media, caption).await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media_options(chat_id, media, caption, reply_to, metadata)
            .await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        if valid_chat_id(chat_id)
            && let Ok(token) = self.inner.token_provider.token().await
        {
            let url = self.inner.api_url(chat_id);
            if let Ok(response) = self
                .inner
                .client
                .get(&url)
                .bearer_auth(token)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                && response.status().is_success()
                && let Ok(info) = response.json::<Value>().await
            {
                let space_type = info
                    .get("spaceType")
                    .or_else(|| info.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let kind = if matches!(space_type.as_str(), "DIRECT_MESSAGE" | "DM") {
                    "dm"
                } else {
                    "group"
                };
                let name = info
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(chat_id);
                return json!({"name": name, "type": kind, "chat_id": chat_id});
            }
        }
        json!({"name": chat_id, "type": "group", "chat_id": chat_id})
    }
}

/// Registry entry: enabled with inbound config plus `GOOGLE_CHAT_SERVICE_ACCOUNT_JSON`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "google_chat",
        "Google Chat",
        PlatformSource::Builtin,
        &["GOOGLE_CHAT_SERVICE_ACCOUNT_JSON"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = GoogleChatConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!(
                    "[google_chat] inbound configuration (http_events_url or project_id + subscription_name) and a service account are required"
                );
                return None;
            }
            if let Err(error) = parsed.validate() {
                eprintln!("[google_chat] {error}");
                return None;
            }
            match GoogleChatPlatform::new(parsed) {
                Ok(mut platform) => {
                    platform = platform.with_platform_config(config.clone());
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[google_chat] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
