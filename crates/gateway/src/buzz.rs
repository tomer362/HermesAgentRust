//! Buzz adapter, ported from upstream `plugins/platforms/buzz/adapter.py` and siblings.
//!
//! Relay operations shell out to the `buzz` CLI (JSON in/out, key passed via environment only)
//! and inbound is either authenticated NIP-42 WebSocket subscriptions (EVENT/CLOSED/NOTICE
//! frames) or bounded CLI polling (`messages get --since`), both dispatching the same
//! normalized events. Covers Nostr bech32 identity helpers + BIP-340 Schnorr auth events,
//! NIP-10 thread-root anchoring, mention addressing (`@name`, hex pubkey, npub, p-tag),
//! reply-to-own wakeups, DM latch classification, forum kinds 45001/45003, sender allowlists,
//! NIP-94 `imeta` validation + integrity-checked attachment caching, CLI send retry ladder
//! (member drift, unresolved presentation mention, self mention), edits/deletes/reactions and
//! reply-mode off/thread routing. Durable cursor persistence, relay media localization via the
//! CLI and out-of-band standalone cron senders remain documented gaps.

pub mod nostr;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized};
use crate::media::{self, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::platform_support::{extra_bool, extra_list, extra_text, parse_csv};
use crate::registry::{PlatformEntry, PlatformSource};

pub const CHAT_KIND: i64 = 9;
pub const DISPATCH_KINDS: [i64; 3] = [9, 45001, 45003];
pub const DEFAULT_POLL_INTERVAL: f64 = 4.0;
pub const MIN_POLL_INTERVAL: f64 = 1.0;
pub const MAX_INBOUND_ATTACHMENTS: usize = 4;
pub const MAX_INBOUND_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_CLI_MESSAGE_CHARS: usize = 900;
pub const WS_MEMBERSHIP_KIND: i64 = 44100;
pub const WS_MEMBERSHIP_SUB_ID: &str = "hermes-buzz-membership";
const SEEN_CAP: usize = 500;
const MAX_ATTACHMENT_FILENAME_BYTES: usize = 120;
const HEX64_RE: &str = r"^[0-9a-f]{64}$";

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("BUZZ_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("BUZZ_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

pub fn normalize_user_ref(reference: &str) -> Option<String> {
    nostr::normalize_user_ref(reference)
}

#[derive(Debug, Clone)]
pub struct BuzzConfig {
    pub relay_url: String,
    pub private_key: String,
    pub auth_tag: Option<Vec<String>>,
    pub cli_path: String,
    pub channels: Vec<String>,
    pub home_channel: String,
    pub poll_interval: f64,
    pub require_mention: bool,
    pub reply_to_mode: String,
    pub transport: String,
    pub allowed_pubkeys: Vec<String>,
    pub reaction_only_pubkeys: Vec<String>,
    pub attachment_hosts: Vec<String>,
    pub profile_root: Option<PathBuf>,
}

impl Default for BuzzConfig {
    fn default() -> Self {
        Self {
            relay_url: String::new(),
            private_key: String::new(),
            auth_tag: None,
            cli_path: String::new(),
            channels: Vec::new(),
            home_channel: String::new(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            require_mention: true,
            reply_to_mode: "first".to_owned(),
            transport: "auto".to_owned(),
            allowed_pubkeys: Vec::new(),
            reaction_only_pubkeys: Vec::new(),
            attachment_hosts: Vec::new(),
            profile_root: None,
        }
    }
}

fn env_first(
    extra: &std::collections::BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    env(env_name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| extra_text(extra, key, "__unused__", &|_| None))
}

fn resolve_cli_path(configured: &str) -> String {
    if !configured.is_empty() {
        let path = PathBuf::from(configured);
        return if path.is_file() {
            path.to_string_lossy().into_owned()
        } else {
            String::new()
        };
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("buzz");
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join("bin").join("buzz");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn credentials_key(data: &Value) -> String {
    for field in ["nsec", "private_key_hex", "private_key"] {
        if let Some(value) = data.get(field).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return value.trim().to_owned();
        }
    }
    String::new()
}

fn resolve_credentials(
    extra: &std::collections::BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Value {
    let configured =
        env_first(extra, "credentials_file", "BUZZ_CREDENTIALS_FILE", env).unwrap_or_default();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if !configured.is_empty() {
        candidates.push(PathBuf::from(configured));
    } else if let Some(home) = std::env::var_os("HOME") {
        let dir = PathBuf::from(home).join(".config").join("buzz");
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains("credentials") && name.ends_with(".json") {
                    candidates.push(entry.path());
                }
            }
            candidates.sort();
        }
    }
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(data) = serde_json::from_str::<Value>(&text)
            && !credentials_key(&data).is_empty()
        {
            return data;
        }
    }
    json!({})
}

impl BuzzConfig {
    pub fn from_extra(
        extra: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let credentials = resolve_credentials(extra, env);
        let private_key =
            env_first(extra, "private_key", "BUZZ_PRIVATE_KEY", env).unwrap_or_default();
        let private_key = if private_key.is_empty() {
            credentials_key(&credentials)
        } else {
            private_key
        };
        let raw_auth_tag =
            env_first(extra, "auth_tag", "BUZZ_AUTH_TAG", env).unwrap_or_else(|| {
                credentials
                    .get("auth_tag")
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default()
            });
        let auth_tag = if raw_auth_tag.trim().is_empty() {
            None
        } else {
            let value = serde_json::from_str::<Value>(raw_auth_tag.trim())
                .unwrap_or_else(|_| Value::String(raw_auth_tag.trim().to_owned()));
            nostr::parse_auth_tag(&value).ok()
        };
        let relay_url = env_first(extra, "relay_url", "BUZZ_RELAY_URL", env)
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned();
        let channels = match env_first(extra, "channels", "BUZZ_CHANNELS", env) {
            Some(raw) => parse_csv(&raw),
            None => extra_list(extra, "channels", "__unused__", &|_| None),
        };
        let poll_interval = env_first(extra, "poll_interval", "BUZZ_POLL_INTERVAL", env)
            .and_then(|raw| raw.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .unwrap_or(DEFAULT_POLL_INTERVAL)
            .max(MIN_POLL_INTERVAL);
        let require_mention = match env_first(extra, "require_mention", "BUZZ_REQUIRE_MENTION", env)
        {
            Some(raw) => !matches!(
                raw.to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            None => extra_bool(extra, "require_mention", "__unused__", true, &|_| None),
        };
        let reply_in_thread = env_first(extra, "reply_in_thread", "BUZZ_REPLY_IN_THREAD", env)
            .or_else(|| {
                extra.get("reply_in_thread").map(|value| match value {
                    Value::Bool(flag) => flag.to_string(),
                    Value::String(text) => text.clone(),
                    _ => String::new(),
                })
            });
        let reply_to_mode = if reply_in_thread.as_deref().is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            )
        }) {
            "off".to_owned()
        } else {
            env_first(extra, "reply_to_mode", "BUZZ_REPLY_TO_MODE", env)
                .unwrap_or_else(|| "first".to_owned())
                .to_ascii_lowercase()
        };
        let transport = env_first(extra, "transport", "BUZZ_TRANSPORT", env)
            .unwrap_or_else(|| "auto".to_owned())
            .to_ascii_lowercase();
        let transport = if matches!(transport.as_str(), "auto" | "websocket" | "poll") {
            transport
        } else {
            "auto".to_owned()
        };
        let parse_pubkeys = |values: Vec<String>| -> Vec<String> {
            let mut out = Vec::new();
            for value in values {
                if let Some(normalized) = normalize_user_ref(&value)
                    && !out.contains(&normalized)
                {
                    out.push(normalized);
                }
            }
            out
        };
        let allowed_tags = |env_name: &str, extra_key: &str| -> Vec<String> {
            match env_first(extra, extra_key, env_name, env) {
                Some(raw) => parse_csv(&raw),
                None => extra_list(extra, extra_key, "__unused__", &|_| None),
            }
        };
        let configured_cli = env_first(extra, "cli_path", "BUZZ_CLI_PATH", env).unwrap_or_default();
        Self {
            relay_url,
            private_key,
            auth_tag,
            cli_path: resolve_cli_path(&configured_cli),
            channels,
            home_channel: env_first(extra, "home_channel", "BUZZ_HOME_CHANNEL", env)
                .unwrap_or_default(),
            poll_interval,
            require_mention,
            reply_to_mode,
            transport,
            allowed_pubkeys: parse_pubkeys(allowed_tags("BUZZ_ALLOWED_USERS", "allowed_users")),
            reaction_only_pubkeys: parse_pubkeys(allowed_tags(
                "BUZZ_REACTION_ONLY_USERS",
                "reaction_only_users",
            )),
            attachment_hosts: extra_list(extra, "attachment_hosts", "__unused__", &|_| None),
            profile_root: extra
                .get("profile_root")
                .and_then(Value::as_str)
                .map(PathBuf::from),
        }
    }

    pub fn configured(&self) -> bool {
        !self.relay_url.trim().is_empty() && !self.private_key.trim().is_empty()
    }
}

#[derive(Default)]
struct Identity {
    self_pubkey: String,
    self_npub: String,
    display_name: String,
}

#[derive(Default)]
struct ChannelState {
    chat_type: String,
    last_ts: i64,
    seen: VecDeque<String>,
    event_meta: HashMap<String, (String, String)>,
}

impl ChannelState {
    fn new(chat_type: &str) -> Self {
        Self {
            chat_type: chat_type.to_owned(),
            ..Self::default()
        }
    }

    fn mark_seen(&mut self, event_id: &str) {
        if event_id.is_empty() || self.seen.iter().any(|id| id == event_id) {
            return;
        }
        self.seen.push_back(event_id.to_owned());
        while self.seen.len() > SEEN_CAP {
            self.seen.pop_front();
        }
    }

    fn is_seen(&self, event_id: &str) -> bool {
        self.seen.iter().any(|id| id == event_id)
    }
}

struct BuzzInner {
    config: BuzzConfig,
    authz: AuthzNames,
    identity: Mutex<Identity>,
    connected: AtomicBool,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    channel_state: Mutex<HashMap<String, ChannelState>>,
    channel_names: Mutex<HashMap<String, String>>,
    channel_meta: Mutex<HashMap<String, Value>>,
    restricted_channels: Mutex<HashSet<String>>,
    user_names: Mutex<HashMap<String, String>>,
    thread_roots: Mutex<VecDeque<(String, Option<String>)>>,
    download_policy: media::FetchPolicy,
    media_policy: Option<MediaPolicy>,
    profile_root: Option<PathBuf>,
    ready: Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
}

pub struct BuzzPlatform {
    inner: Arc<BuzzInner>,
}

fn run_buzz_env(config: &BuzzConfig) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert(
        "PATH".to_owned(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".to_owned()),
    );
    if let Ok(home) = std::env::var("HOME") {
        env.insert("HOME".to_owned(), home);
    }
    env.insert("BUZZ_RELAY_URL".to_owned(), config.relay_url.clone());
    env.insert("BUZZ_PRIVATE_KEY".to_owned(), config.private_key.clone());
    if let Some(tag) = &config.auth_tag {
        env.insert(
            "BUZZ_AUTH_TAG".to_owned(),
            serde_json::to_string(tag).unwrap_or_else(|_| "[]".to_owned()),
        );
    }
    env
}

pub fn cli_error_message(stderr: &str, returncode: i32) -> String {
    let text = stderr.trim();
    if let Ok(data) = serde_json::from_str::<Value>(text)
        && let Some(object) = data.as_object()
        && let Some(detail) = object
            .get("message")
            .and_then(Value::as_str)
            .filter(|detail| !detail.trim().is_empty())
    {
        let category = object
            .get("error")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("error")
            .trim();
        return format!("{category}: {} (exit {returncode})", detail.trim());
    }
    if text.is_empty() {
        format!("buzz CLI failed with exit code {returncode}")
    } else {
        text.chars().take(MAX_CLI_MESSAGE_CHARS).collect()
    }
}

pub fn parse_send_receipt(stdout: &str) -> std::result::Result<String, String> {
    let data: Value =
        serde_json::from_str(stdout).map_err(|_| "invalid CLI response".to_owned())?;
    let Some(object) = data.as_object() else {
        return Err("invalid CLI response".to_owned());
    };
    if object.get("accepted").and_then(Value::as_bool) == Some(false) {
        let detail = object
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("message was not accepted");
        return Err(detail.chars().take(MAX_CLI_MESSAGE_CHARS).collect());
    }
    let event_id = object
        .get("event_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "invalid CLI response".to_owned())?;
    if object.get("accepted").and_then(Value::as_bool) != Some(true) {
        return Err("invalid CLI response".to_owned());
    }
    Ok(event_id.to_owned())
}

fn e_tags(event: &Value) -> Vec<(String, String)> {
    event
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(|tag| {
                    let items = tag.as_array()?;
                    if items.len() < 2 || items[0].as_str() != Some("e") {
                        return None;
                    }
                    let target = items[1].as_str().unwrap_or("").to_owned();
                    let marker = items
                        .get(3)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    Some((target, marker))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn event_reply_parent_id(event: &Value) -> Option<String> {
    let mut reply_id = None;
    let mut root_id = None;
    let mut last_e = None;
    for (raw_target, marker) in e_tags(event) {
        let target = raw_target.trim().to_owned();
        if target.is_empty() {
            continue;
        }
        last_e = Some(target.clone());
        if marker == "reply" {
            reply_id = Some(target);
        } else if marker == "root" {
            root_id = Some(target);
        }
    }
    reply_id.or(root_id).or(last_e)
}

pub fn extract_thread_root(event: &Value) -> Option<String> {
    let mut root = None;
    let mut reply = None;
    for (target, marker) in e_tags(event) {
        let marker = marker.to_ascii_lowercase();
        if marker == "root" {
            root = Some(target);
        } else if marker == "reply" || reply.is_none() {
            reply = Some(target);
        }
    }
    root.or(reply)
}

pub fn p_tagged(event: &Value, pubkey: &str) -> bool {
    event
        .get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter().any(|tag| {
                tag.as_array().is_some_and(|items| {
                    items.len() > 1
                        && items[0].as_str() == Some("p")
                        && items[1]
                            .as_str()
                            .is_some_and(|value| value.eq_ignore_ascii_case(pubkey))
                })
            })
        })
}

fn safe_attachment_filename(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '\0'))
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        return "attachment.bin".to_owned();
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > MAX_ATTACHMENT_FILENAME_BYTES {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "attachment.bin".to_owned()
    } else {
        out
    }
}

pub fn parse_imeta_attachments(event: &Value) -> (Vec<Value>, usize) {
    let Some(tags) = event.get("tags").and_then(Value::as_array) else {
        return (Vec::new(), 0);
    };
    let hex_re = Regex::new(HEX64_RE).unwrap();
    let mut attachments = Vec::new();
    let mut rejected = 0usize;
    let mut total_bytes = 0u64;
    for tag in tags {
        let Some(items) = tag.as_array() else {
            continue;
        };
        if items.first().and_then(Value::as_str) != Some("imeta") {
            continue;
        }
        if attachments.len() >= MAX_INBOUND_ATTACHMENTS {
            rejected += 1;
            continue;
        }
        let mut fields: HashMap<String, String> = HashMap::new();
        for field in items.iter().skip(1).filter_map(Value::as_str) {
            if let Some((key, value)) = field.split_once(' ')
                && !key.is_empty()
                && !fields.contains_key(key)
            {
                fields.insert(key.to_owned(), value.trim().to_owned());
            }
        }
        let url = fields.get("url").cloned().unwrap_or_default();
        let digest = fields
            .get("x")
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        let Ok(parsed) = reqwest::Url::parse(&url) else {
            rejected += 1;
            continue;
        };
        let size = fields
            .get("size")
            .and_then(|value| value.parse::<u64>().ok());
        let host = parsed.host_str().unwrap_or("");
        if parsed.scheme() != "https"
            || host.is_empty()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
            || !hex_re.is_match(&digest)
            || !size.is_some_and(|size| size > 0 && size <= MAX_INBOUND_ATTACHMENT_BYTES)
            || total_bytes + size.unwrap_or(0) > MAX_INBOUND_ATTACHMENT_BYTES
        {
            rejected += 1;
            continue;
        }
        let size = size.unwrap_or(0);
        total_bytes += size;
        attachments.push(json!({
            "url": url,
            "sha256": digest,
            "size": size,
            "filename": safe_attachment_filename(fields.get("filename").map(String::as_str).unwrap_or("")),
            "mime_type": fields.get("m").map(|value| value.chars().take(255).collect::<String>()).unwrap_or_default(),
        }));
    }
    (attachments, rejected)
}

fn attachment_origin(value: &str) -> Option<(String, u16)> {
    let parsed = if value.contains("://") {
        reqwest::Url::parse(value).ok()?
    } else {
        reqwest::Url::parse(&format!("https://{value}")).ok()?
    };
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((host, port))
}

type RelaySink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;
type RelaySource = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

async fn read_ws_json(source: &mut RelaySource) -> Option<Value> {
    loop {
        match source.next().await {
            Some(Ok(WsMessage::Text(text))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    return Some(value);
                }
            }
            Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => return None,
            _ => {}
        }
    }
}

impl BuzzPlatform {
    pub fn new(config: BuzzConfig, profile_root: Option<PathBuf>) -> Result<Self> {
        let effective_root = profile_root.or_else(|| config.profile_root.clone());
        let media_policy = effective_root
            .as_ref()
            .map(|root| MediaPolicy::from_profile(root));
        Ok(Self {
            inner: Arc::new(BuzzInner {
                config,
                authz: authz_names(),
                identity: Mutex::default(),
                connected: AtomicBool::new(false),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                channel_state: Mutex::default(),
                channel_names: Mutex::default(),
                channel_meta: Mutex::default(),
                restricted_channels: Mutex::default(),
                user_names: Mutex::default(),
                thread_roots: Mutex::default(),
                download_policy: media::FetchPolicy {
                    max_bytes: MAX_INBOUND_ATTACHMENT_BYTES,
                    ..media::FetchPolicy::default()
                },
                media_policy,
                profile_root: effective_root,
                ready: Mutex::default(),
            }),
        })
    }

    /// Override the pinned attachment download policy (DNS lookup / private-address seam for
    /// tests and explicit deployment wiring).
    pub fn with_download_policy(mut self, policy: media::FetchPolicy) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.download_policy = policy;
        }
        self
    }

    pub fn config(&self) -> &BuzzConfig {
        &self.inner.config
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn self_pubkey(&self) -> String {
        self.inner
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .self_pubkey
            .clone()
    }

    fn websocket_url(&self) -> std::result::Result<String, String> {
        let parsed =
            reqwest::Url::parse(&self.inner.config.relay_url).map_err(|error| error.to_string())?;
        let scheme = match parsed.scheme() {
            "http" => "ws",
            "https" => "wss",
            "ws" => "ws",
            "wss" => "wss",
            other => {
                return Err(format!(
                    "Buzz relay URL must use http(s) or ws(s), got {other}"
                ));
            }
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| "missing relay host".to_owned())?;
        let mut url = format!("{scheme}://{host}");
        if let Some(port) = parsed.port() {
            url.push_str(&format!(":{port}"));
        }
        url.push_str(parsed.path());
        if let Some(query) = parsed.query() {
            url.push('?');
            url.push_str(query);
        }
        Ok(url)
    }

    async fn run_cli(&self, args: &[String], input_text: Option<&str>) -> (i32, String, String) {
        let cli = self.inner.config.cli_path.clone();
        if cli.is_empty() {
            return (127, String::new(), "buzz CLI binary not found".to_owned());
        }
        let mut command = Command::new(&cli);
        command
            .args(args)
            .env_clear()
            .envs(run_buzz_env(&self.inner.config))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if input_text.is_some() {
            command.stdin(std::process::Stdio::piped());
        } else {
            command.stdin(std::process::Stdio::null());
        }
        command.kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return (127, String::new(), error.to_string()),
        };
        if let Some(text) = input_text
            && let Some(mut stdin) = child.stdin.take()
        {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(text.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let output = match tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return (1, String::new(), error.to_string()),
            Err(_) => {
                return (
                    124,
                    String::new(),
                    json!({"error":"timeout","message":format!("buzz {} timed out after 30s", args.first().map(String::as_str).unwrap_or(""))}).to_string(),
                );
            }
        };
        (
            output.status.code().unwrap_or(4),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    async fn cli_json(&self, args: &[String], default: Value) -> Value {
        let (code, stdout, _) = self.run_cli(args, None).await;
        if code == 0 {
            serde_json::from_str::<Value>(&stdout).unwrap_or(default)
        } else {
            default
        }
    }

    fn parse_json_list(text: &str) -> Vec<Value> {
        serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|value| value.as_array().cloned())
            .map(|items| items.into_iter().filter(|item| item.is_object()).collect())
            .unwrap_or_default()
    }

    fn set_identity(&self, pubkey: &str, display_name: &str) {
        let mut identity = self
            .inner
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        identity.self_pubkey = pubkey.to_ascii_lowercase();
        identity.self_npub = nostr::hex_to_npub(pubkey).unwrap_or_default();
        identity.display_name = display_name.to_owned();
    }

    fn sender_authorized(&self, pubkey: &str, chat_type: ChatType, chat_id: &str) -> bool {
        if !self.inner.config.allowed_pubkeys.is_empty() {
            return self
                .inner
                .config
                .allowed_pubkeys
                .iter()
                .any(|entry| entry == pubkey);
        }
        let mut source = SessionSource::new(PlatformId::new("buzz"), chat_id.to_owned());
        source.chat_type = chat_type;
        source.user_id = Some(pubkey.to_owned());
        let env = |name: &str| hermes_config::credentials::get(name);
        is_authorized(&source, &self.inner.authz, None, &env)
    }

    fn maybe_latch_dm(&self, channel_id: &str, event: &Value, chat_type: &mut String) {
        if *chat_type == "dm" {
            return;
        }
        let Some(meta) = self
            .inner
            .channel_meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel_id)
            .cloned()
        else {
            return;
        };
        let name = meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let description = meta
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name != "DM" || !description.is_empty() {
            return;
        }
        let pubkey = event
            .get("pubkey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let self_pubkey = self.self_pubkey();
        let content = event.get("content").and_then(Value::as_str).unwrap_or("");
        if event.get("kind").and_then(Value::as_i64) == Some(CHAT_KIND)
            && !pubkey.is_empty()
            && pubkey != self_pubkey
            && p_tagged(event, &self_pubkey)
            && !self.is_mentioned(content)
        {
            *chat_type = "dm".to_owned();
            self.inner
                .channel_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(channel_id.to_owned())
                .or_insert_with(|| "DM".to_owned());
        }
    }

    fn is_mentioned(&self, content: &str) -> bool {
        let identity = self
            .inner
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lower = content.to_ascii_lowercase();
        if !identity.self_pubkey.is_empty() && contains_hex_token(&lower, &identity.self_pubkey) {
            return true;
        }
        if !identity.self_npub.is_empty()
            && contains_word_token(&lower, &identity.self_npub.to_ascii_lowercase())
        {
            return true;
        }
        if !identity.display_name.is_empty() {
            let needle = format!("@{}", identity.display_name.to_ascii_lowercase());
            if contains_at_mention(&lower, &needle) {
                return true;
            }
        }
        false
    }

    fn is_addressed(&self, event: &Value) -> bool {
        let content = event.get("content").and_then(Value::as_str).unwrap_or("");
        let self_pubkey = self.self_pubkey();
        self.is_mentioned(content) || (!self_pubkey.is_empty() && p_tagged(event, &self_pubkey))
    }

    fn strip_mention(&self, content: &str) -> String {
        let identity = self
            .inner
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = content.trim();
        let lower = text.to_ascii_lowercase();
        let mut cut = 0usize;
        if !identity.display_name.is_empty() {
            let needle = format!("@{}", identity.display_name.to_ascii_lowercase());
            if lower.starts_with(&needle) && at_mention_boundary(&lower, &needle, 0) {
                cut = needle.len();
            }
        }
        if cut == 0 && !identity.self_npub.is_empty() {
            let npub = identity.self_npub.to_ascii_lowercase();
            for prefix in ["@", ""] {
                let needle = format!("{prefix}{npub}");
                if lower.starts_with(&needle) && word_boundary_after(&lower, needle.len()) {
                    cut = needle.len();
                    break;
                }
            }
        }
        if cut == 0 && !identity.self_pubkey.is_empty() {
            let pubkey = identity.self_pubkey.to_ascii_lowercase();
            for prefix in ["@", ""] {
                let needle = format!("{prefix}{pubkey}");
                if lower.starts_with(&needle) && hex_boundary_after(&lower, needle.len()) {
                    cut = needle.len();
                    break;
                }
            }
        }
        if cut == 0 {
            return text.to_owned();
        }
        let remainder = text[cut..].trim_start_matches([' ', ',', ':', '-']).trim();
        if remainder.is_empty() {
            text.to_owned()
        } else {
            remainder.to_owned()
        }
    }

    async fn resolve_user_name(&self, pubkey: &str) -> String {
        if let Some(name) = self
            .inner
            .user_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(pubkey)
            .cloned()
        {
            return name;
        }
        let args = vec![
            "users".to_owned(),
            "get".to_owned(),
            "--pubkey".to_owned(),
            pubkey.to_owned(),
        ];
        let (code, stdout, _) = self.run_cli(&args, None).await;
        let profiles = if code == 0 {
            Self::parse_json_list(&stdout)
        } else {
            Vec::new()
        };
        let name = profiles
            .first()
            .and_then(|profile| profile.get("display_name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let fallback = nostr::hex_to_npub(pubkey).unwrap_or_else(|| pubkey.to_owned());
                fallback.chars().take(16).collect()
            });
        self.inner
            .user_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pubkey.to_owned(), name.clone());
        name
    }

    fn record_thread_root(&self, event_id: &str, event: &Value) {
        if event_id.is_empty() {
            return;
        }
        let mut roots = self
            .inner
            .thread_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        roots.push_back((event_id.to_owned(), extract_thread_root(event)));
        while roots.len() > 512 {
            roots.pop_front();
        }
    }

    fn resolve_reply_anchor(&self, anchor: &str) -> String {
        self.inner
            .thread_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|(event_id, _)| event_id == anchor)
            .and_then(|(_, root)| root.clone())
            .unwrap_or_else(|| anchor.to_owned())
    }

    fn reply_args(&self, anchor: Option<&str>) -> Vec<String> {
        if self.inner.config.reply_to_mode == "off" {
            return Vec::new();
        }
        let Some(anchor) = anchor.filter(|value| !value.is_empty()) else {
            return Vec::new();
        };
        vec!["--reply-to".to_owned(), self.resolve_reply_anchor(anchor)]
    }

    async fn allowed_origins(&self) -> HashSet<(String, u16)> {
        let mut origins = HashSet::new();
        if let Some(origin) = attachment_origin(&self.inner.config.relay_url) {
            origins.insert(origin);
        }
        for host in &self.inner.config.attachment_hosts {
            if let Some(origin) = attachment_origin(host) {
                origins.insert(origin);
            }
        }
        origins
    }

    async fn download_attachment(&self, metadata: &Value) -> Option<MediaAttachment> {
        let url = metadata.get("url").and_then(Value::as_str)?;
        let parsed = reqwest::Url::parse(url).ok()?;
        let origin = (
            parsed
                .host_str()?
                .trim_end_matches('.')
                .to_ascii_lowercase(),
            parsed.port_or_known_default()?,
        );
        if !self.allowed_origins().await.contains(&origin) {
            return None;
        }
        // Shared gateway::media connect-time DNS-pinned client: the allowed origin cannot
        // resolve to a private/metadata address at dial time (DNS rebinding protection).
        let client = media::pinned_download_client(&self.inner.download_policy).ok()?;
        let response = client.get(url).send().await.ok()?;
        if response.status().as_u16() != 200 {
            return None;
        }
        let expected_size = metadata.get("size").and_then(Value::as_u64)?;
        if let Some(length) = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            && length.trim().parse::<u64>().ok()? != expected_size
        {
            return None;
        }
        let bytes = response.bytes().await.ok()?;
        if bytes.len() as u64 != expected_size {
            return None;
        }
        let digest = Sha256::digest(&bytes);
        let digest_hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        if digest_hex != metadata.get("sha256").and_then(Value::as_str).unwrap_or("") {
            return None;
        }
        let filename = metadata
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("attachment.bin");
        let mime = metadata
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let (kind, media_kind, ext) = if mime.starts_with("image/") {
            (
                MessageType::Photo,
                MediaKind::Image,
                media::extension_for_mime(&mime, ".jpg"),
            )
        } else if mime.starts_with("video/") {
            (
                MessageType::Video,
                MediaKind::Video,
                media::extension_for_mime(&mime, ".mp4"),
            )
        } else if mime.starts_with("audio/") {
            (
                MessageType::Audio,
                MediaKind::Audio,
                media::extension_for_mime(&mime, ".mp3"),
            )
        } else {
            let ext = Path::new(filename)
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| format!(".{value}"))
                .unwrap_or_else(|| ".bin".to_owned());
            (MessageType::Document, MediaKind::Document, ext)
        };
        let profile = self.inner.profile_root.as_ref()?;
        let path = media::cache_media_bytes(profile, media_kind, &ext, &bytes).ok()?;
        Some(MediaAttachment {
            kind,
            location: path.to_string_lossy().into_owned(),
            mime_type: Some(if mime.is_empty() {
                "application/octet-stream".to_owned()
            } else {
                mime
            }),
            file_name: Some(filename.to_owned()),
        })
    }

    async fn handle_event(&self, channel_id: &str, event: &Value) {
        let event_id = event
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if event_id.is_empty() {
            return;
        }
        let created_at = event.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let mut chat_type = {
            let mut states = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let state = states
                .entry(channel_id.to_owned())
                .or_insert_with(|| ChannelState::new("group"));
            if state.is_seen(&event_id) {
                return;
            }
            state.mark_seen(&event_id);
            state.last_ts = state.last_ts.max(created_at);
            state.chat_type.clone()
        };
        let kind = event.get("kind").and_then(Value::as_i64).unwrap_or(0);
        if !DISPATCH_KINDS.contains(&kind) {
            return;
        }
        let pubkey = event
            .get("pubkey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let content = event.get("content").and_then(Value::as_str).unwrap_or("");
        let (attachment_metadata, rejected_attachments) = parse_imeta_attachments(event);
        if pubkey.is_empty()
            || (content.trim().is_empty()
                && attachment_metadata.is_empty()
                && rejected_attachments == 0)
        {
            return;
        }
        {
            let mut states = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = states.get_mut(channel_id) {
                let snippet: String = content.chars().take(500).collect();
                state
                    .event_meta
                    .insert(event_id.clone(), (pubkey.clone(), snippet));
                while state.event_meta.len() > SEEN_CAP {
                    if let Some(key) = state.event_meta.keys().next().cloned() {
                        state.event_meta.remove(&key);
                    } else {
                        break;
                    }
                }
            }
        }
        if pubkey == self.self_pubkey() {
            return;
        }
        self.maybe_latch_dm(channel_id, event, &mut chat_type);
        if let Ok(states) = self.inner.channel_state.lock()
            && let Some(state) = states.get(channel_id)
        {
            chat_type = state.chat_type.clone();
        }
        let is_dm = chat_type == "dm";
        let reply_parent_id = event_reply_parent_id(event);
        let reply_meta = {
            let states = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reply_parent_id.as_deref().and_then(|parent| {
                states
                    .get(channel_id)
                    .and_then(|state| state.event_meta.get(parent))
                    .cloned()
            })
        };
        let reply_to_is_own = reply_meta
            .as_ref()
            .is_some_and(|(author, _)| author == &self.self_pubkey());
        if !is_dm
            && self.inner.config.require_mention
            && !self.is_addressed(event)
            && !reply_to_is_own
        {
            return;
        }
        if !self.inner.config.allowed_pubkeys.is_empty()
            && !self
                .inner
                .config
                .allowed_pubkeys
                .iter()
                .any(|entry| entry == &pubkey)
        {
            if self
                .inner
                .config
                .reaction_only_pubkeys
                .iter()
                .any(|entry| entry == &pubkey)
                && p_tagged(event, &self.self_pubkey())
                && self.is_mentioned(content)
            {
                let _ = self.react(channel_id, &event_id, "👀").await;
            }
            return;
        }
        let mut dispatch_text = self.strip_mention(content);
        let thread_id = extract_thread_root(event);
        self.record_thread_root(&event_id, event);
        let chat_type_enum = if is_dm { ChatType::Dm } else { ChatType::Group };
        let mut attachments = Vec::new();
        if !attachment_metadata.is_empty()
            && self.sender_authorized(&pubkey, chat_type_enum, channel_id)
        {
            for metadata in &attachment_metadata {
                if let Some(attachment) = self.download_attachment(metadata).await {
                    attachments.push(attachment);
                }
            }
        }
        if rejected_attachments > 0 {
            let note = format!(
                "[{} Buzz attachment(s) rejected as malformed or over limits.]",
                if rejected_attachments > 999 {
                    "999+".to_owned()
                } else {
                    rejected_attachments.to_string()
                }
            );
            dispatch_text = format!("{dispatch_text}\n{note}").trim().to_owned();
        }
        let failed = attachment_metadata.len().saturating_sub(attachments.len());
        if failed > 0 && self.sender_authorized(&pubkey, chat_type_enum, channel_id) {
            dispatch_text = format!(
                "{dispatch_text}\n[{failed} Buzz attachment(s) could not be downloaded or failed integrity checks.]"
            )
            .trim()
            .to_owned();
        }
        let message_type = if attachments.is_empty() {
            MessageType::Text
        } else {
            let kinds: HashSet<MessageType> = attachments.iter().map(|item| item.kind).collect();
            if kinds.len() == 1 {
                kinds.into_iter().next().unwrap_or(MessageType::Document)
            } else {
                MessageType::Document
            }
        };
        let user_name = self.resolve_user_name(&pubkey).await;
        let chat_name = self
            .inner
            .channel_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel_id)
            .cloned()
            .unwrap_or_else(|| channel_id.to_owned());
        let mut source = SessionSource::new(PlatformId::new("buzz"), channel_id.to_owned());
        source.chat_name = Some(chat_name);
        source.chat_type = chat_type_enum;
        source.user_id = Some(pubkey);
        source.user_name = Some(user_name);
        source.thread_id = thread_id;
        source.message_id = Some(event_id.clone());
        let mut message = MessageEvent {
            text: dispatch_text,
            message_type,
            source,
            message_id: Some(event_id),
            media: attachments,
            reply_to_message_id: reply_parent_id,
            reply_to_text: reply_meta.as_ref().map(|(_, snippet)| snippet.clone()),
            reply_to_is_own_message: reply_to_is_own,
            channel_prompt: None,
            timestamp: (created_at > 0).then_some(created_at as f64),
            admission_seq: None,
        };
        if message.text.starts_with('/') {
            message.message_type = MessageType::Command;
        }
        let sender = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sender) = sender {
            let _ = sender.send(message).await;
        }
    }

    async fn seed_channel(&self, channel_id: &str, chat_type: &str) {
        {
            let mut states = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            states
                .entry(channel_id.to_owned())
                .or_insert_with(|| ChannelState::new(chat_type));
        }
        let args = vec![
            "messages".to_owned(),
            "get".to_owned(),
            "--channel".to_owned(),
            channel_id.to_owned(),
            "--limit".to_owned(),
            "50".to_owned(),
        ];
        let (code, stdout, _) = self.run_cli(&args, None).await;
        let events = if code == 0 {
            Self::parse_json_list(&stdout)
        } else {
            Vec::new()
        };
        let mut states = self
            .inner
            .channel_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = states
            .entry(channel_id.to_owned())
            .or_insert_with(|| ChannelState::new(chat_type));
        for event in events {
            if let Some(id) = event.get("id").and_then(Value::as_str) {
                state.mark_seen(id);
            }
            state.last_ts = state
                .last_ts
                .max(event.get("created_at").and_then(Value::as_i64).unwrap_or(0));
            if let Some(id) = event.get("id").and_then(Value::as_str) {
                let snippet = event
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(500)
                    .collect();
                state.event_meta.insert(
                    id.to_owned(),
                    (
                        event
                            .get("pubkey")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase(),
                        snippet,
                    ),
                );
            }
        }
    }

    async fn discover_dms(&self, seed: bool) {
        let (code, stdout, _) = self
            .run_cli(&["dms".to_owned(), "list".to_owned()], None)
            .await;
        let dms = if code == 0 {
            Self::parse_json_list(&stdout)
        } else {
            Vec::new()
        };
        for dm in dms {
            let Some(dm_id) = dm
                .get("dm_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let watched = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(dm_id);
            if !watched {
                if seed {
                    self.seed_channel(dm_id, "dm").await;
                } else {
                    self.inner
                        .channel_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(dm_id.to_owned(), ChannelState::new("dm"));
                }
            }
            self.inner
                .channel_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(dm_id.to_owned())
                .or_insert_with(|| "DM".to_owned());
        }
        let (code, stdout, _) = self
            .run_cli(&["channels".to_owned(), "list".to_owned()], None)
            .await;
        if code != 0 {
            return;
        }
        for channel in Self::parse_json_list(&stdout) {
            let Some(channel_id) = channel
                .get("channel_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            self.inner
                .channel_meta
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(channel_id.to_owned(), channel.clone());
            self.inner
                .channel_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(channel_id.to_owned())
                .or_insert_with(|| {
                    channel
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(channel_id)
                        .to_owned()
                });
            if self
                .inner
                .restricted_channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(channel_id)
            {
                continue;
            }
            let name = channel
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let description = channel
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let is_dm_shape = name == "DM" && description.is_empty();
            let existing = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(channel_id);
            if is_dm_shape {
                let handled = {
                    let mut states = self
                        .inner
                        .channel_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(state) = states.get_mut(channel_id) {
                        state.chat_type = "dm".to_owned();
                        true
                    } else if !seed {
                        states.insert(channel_id.to_owned(), ChannelState::new("dm"));
                        true
                    } else {
                        false
                    }
                };
                if !handled {
                    self.seed_channel(channel_id, "dm").await;
                }
            } else if !existing && !seed && self.inner.config.channels.is_empty() {
                self.seed_channel(channel_id, "group").await;
            }
        }
    }

    /// One poll sweep across every watched channel (also used by tests deterministically).
    pub async fn poll_once(&self) -> Result<()> {
        self.discover_dms(false).await;
        let channels: Vec<(String, i64)> = self
            .inner
            .channel_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(id, state)| (id.clone(), state.last_ts))
            .collect();
        for (channel_id, last_ts) in channels {
            let mut args = vec![
                "messages".to_owned(),
                "get".to_owned(),
                "--channel".to_owned(),
                channel_id.clone(),
                "--limit".to_owned(),
                "50".to_owned(),
            ];
            if last_ts > 0 {
                args.push("--since".to_owned());
                args.push(last_ts.to_string());
            }
            let (code, stdout, _) = self.run_cli(&args, None).await;
            if code != 0 {
                continue;
            }
            for event in Self::parse_json_list(&stdout) {
                self.handle_event(&channel_id, &event).await;
            }
        }
        Ok(())
    }

    fn spawn_poll_loop(&self) {
        let inner = self.inner.clone();
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        tokio::spawn(async move {
            let interval = Duration::from_secs_f64(inner.config.poll_interval);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(interval) => {
                        let platform = BuzzPlatform { inner: inner.clone() };
                        let _ = platform.poll_once().await;
                    }
                }
            }
        });
    }

    async fn authenticate_websocket(
        &self,
        sink: &mut RelaySink,
        source: &mut RelaySource,
    ) -> std::result::Result<(), String> {
        let first = tokio::time::timeout(Duration::from_secs(20), read_ws_json(source))
            .await
            .map_err(|_| "Buzz relay did not send a NIP-42 AUTH challenge".to_owned())?
            .ok_or_else(|| "Buzz relay did not send a NIP-42 AUTH challenge".to_owned())?;
        let items = first
            .as_array()
            .ok_or_else(|| "Buzz relay did not send a NIP-42 AUTH challenge".to_owned())?;
        if items.first().and_then(Value::as_str) != Some("AUTH") {
            return Err("Buzz relay did not send a NIP-42 AUTH challenge".to_owned());
        }
        let challenge = items.get(1).and_then(Value::as_str).unwrap_or("");
        let relay_url = self.websocket_url()?;
        let event = nostr::build_auth_event(
            &self.inner.config.private_key,
            challenge,
            &relay_url,
            self.inner.config.auth_tag.as_deref(),
            None,
            None,
        )?;
        let event_id = event
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let frame = json!(["AUTH", event]).to_string();
        sink.send(WsMessage::Text(frame.into()))
            .await
            .map_err(|error| error.to_string())?;
        loop {
            let response = tokio::time::timeout(Duration::from_secs(20), read_ws_json(source))
                .await
                .map_err(|_| "Buzz WebSocket AUTH timed out".to_owned())?
                .ok_or_else(|| "Buzz WebSocket AUTH failed".to_owned())?;
            let Some(items) = response.as_array() else {
                continue;
            };
            let kind = items.first().and_then(Value::as_str).unwrap_or("");
            if kind == "OK" && items.get(1).and_then(Value::as_str) == Some(event_id.as_str()) {
                if items.get(2).and_then(Value::as_bool) == Some(true) {
                    return Ok(());
                }
                return Err(format!(
                    "Buzz WebSocket AUTH rejected: {}",
                    items
                        .get(3)
                        .and_then(Value::as_str)
                        .unwrap_or("authentication failed")
                ));
            }
            if matches!(kind, "NOTICE" | "CLOSED") {
                return Err(format!(
                    "Buzz WebSocket AUTH failed: {}",
                    items
                        .last()
                        .and_then(Value::as_str)
                        .unwrap_or("authentication failed")
                ));
            }
        }
    }

    fn subscribe_frames(&self) -> Vec<(String, Option<String>, String)> {
        let channels: Vec<String> = self
            .inner
            .channel_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let mut frames = Vec::new();
        for (index, channel_id) in channels.iter().enumerate() {
            let last_ts = self
                .inner
                .channel_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(channel_id)
                .map_or(0, |state| state.last_ts);
            let subscription_id = format!("hermes-buzz-{index}");
            let mut filter = json!({"kinds": DISPATCH_KINDS, "#h": [channel_id]});
            if last_ts > 0 {
                filter["since"] = json!((last_ts - 1).max(0));
            } else {
                filter["limit"] = json!(50);
            }
            frames.push((
                subscription_id,
                Some(channel_id.clone()),
                json!(["REQ", format!("hermes-buzz-{index}"), filter]).to_string(),
            ));
        }
        let self_pubkey = self.self_pubkey();
        if !self_pubkey.is_empty() {
            let filter = json!({
                "kinds": [WS_MEMBERSHIP_KIND],
                "#p": [self_pubkey],
                "since": (chrono::Utc::now().timestamp() - 60).max(0),
            });
            frames.push((
                WS_MEMBERSHIP_SUB_ID.to_owned(),
                None,
                json!(["REQ", WS_MEMBERSHIP_SUB_ID, filter]).to_string(),
            ));
        }
        frames
    }

    async fn websocket_loop(&self) {
        let send_ready = self
            .inner
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mut ready = send_ready;
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            let mut announced = false;
            loop {
                if shutdown.is_cancelled() {
                    break;
                }
                let platform = BuzzPlatform {
                    inner: inner.clone(),
                };
                let Ok(url) = platform.websocket_url() else {
                    break;
                };
                let connected = tokio::select! {
                    () = shutdown.cancelled() => break,
                    result = tokio_tungstenite::connect_async(&url) => result,
                };
                let Ok((stream, _)) = connected else {
                    if let Some(sender) = ready.take() {
                        let _ = sender.send(false);
                    }
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                };
                let (mut sink, mut source) = stream.split();
                if platform
                    .authenticate_websocket(&mut sink, &mut source)
                    .await
                    .is_err()
                {
                    if let Some(sender) = ready.take() {
                        let _ = sender.send(false);
                    }
                    if inner.config.transport == "websocket" && !announced {
                        break;
                    }
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
                let mut subscriptions: HashMap<String, Option<String>> = HashMap::new();
                let mut ok = true;
                for (sub_id, channel, frame) in platform.subscribe_frames() {
                    if sink.send(WsMessage::Text(frame.into())).await.is_err() {
                        ok = false;
                        break;
                    }
                    subscriptions.insert(sub_id, channel);
                }
                if !ok {
                    continue;
                }
                backoff = Duration::from_secs(1);
                inner.connected.store(true, Ordering::SeqCst);
                if !announced {
                    announced = true;
                    if let Some(sender) = ready.take() {
                        let _ = sender.send(true);
                    }
                }
                loop {
                    let next = tokio::select! {
                        () = shutdown.cancelled() => break,
                        next = source.next() => next,
                    };
                    let Some(next) = next else { break };
                    let Ok(message) = next else { break };
                    match message {
                        WsMessage::Text(text) => {
                            let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            let Some(items) = frame.as_array() else {
                                continue;
                            };
                            match items.first().and_then(Value::as_str).unwrap_or("") {
                                "EVENT" if items.len() >= 3 => {
                                    let sub_id = items[1].as_str().unwrap_or("");
                                    let event = &items[2];
                                    if sub_id == WS_MEMBERSHIP_SUB_ID {
                                        let _ = platform.poll_once().await;
                                        continue;
                                    }
                                    if let Some(Some(channel_id)) = subscriptions.get(sub_id) {
                                        platform.handle_event(channel_id, event).await;
                                    }
                                }
                                "CLOSED" => {
                                    let sub_id = items.get(1).and_then(Value::as_str).unwrap_or("");
                                    let detail = items
                                        .last()
                                        .and_then(Value::as_str)
                                        .unwrap_or("subscription closed")
                                        .to_ascii_lowercase();
                                    let rejected = detail.contains("restricted")
                                        || detail.contains("not a channel member")
                                        || detail.contains("auth-required");
                                    if rejected {
                                        if let Some(Some(channel_id)) = subscriptions.remove(sub_id)
                                        {
                                            inner
                                                .restricted_channels
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .insert(channel_id.clone());
                                            inner
                                                .channel_state
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .remove(&channel_id);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        WsMessage::Ping(payload) => {
                            let _ = sink.send(WsMessage::Pong(payload)).await;
                        }
                        WsMessage::Close(_) => break,
                        _ => {}
                    }
                }
                inner.connected.store(false, Ordering::SeqCst);
                if shutdown.is_cancelled() {
                    break;
                }
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(backoff) => {}
                }
            }
            inner.connected.store(false, Ordering::SeqCst);
        });
    }

    async fn mention_pubkeys_for(&self, channel_id: &str, content: &str) -> Vec<String> {
        if !content.contains('@') {
            return Vec::new();
        }
        let self_pubkey = self.self_pubkey();
        let args = vec![
            "channels".to_owned(),
            "members".to_owned(),
            "--channel".to_owned(),
            channel_id.to_owned(),
        ];
        let mut members: Vec<String> = Vec::new();
        for row in self
            .cli_json(&args, json!([]))
            .await
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let pubkey = row
                .as_str()
                .map(str::to_owned)
                .or_else(|| row.get("pubkey").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !pubkey.is_empty() && pubkey != self_pubkey && !members.contains(&pubkey) {
                members.push(pubkey);
            }
        }
        if members.is_empty() {
            let args = vec![
                "messages".to_owned(),
                "get".to_owned(),
                "--channel".to_owned(),
                channel_id.to_owned(),
                "--limit".to_owned(),
                "50".to_owned(),
            ];
            for message in self
                .cli_json(&args, json!([]))
                .await
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                if let Some(pubkey) = message.get("pubkey").and_then(Value::as_str) {
                    let pubkey = pubkey.to_ascii_lowercase();
                    if pubkey != self_pubkey && !members.contains(&pubkey) {
                        members.push(pubkey);
                    }
                }
                if let Some(tags) = message.get("tags").and_then(Value::as_array) {
                    for tag in tags {
                        if let Some(items) = tag.as_array()
                            && items.len() > 1
                            && items[0].as_str() == Some("p")
                            && let Some(pubkey) = items[1].as_str()
                        {
                            let pubkey = pubkey.to_ascii_lowercase();
                            if pubkey != self_pubkey && !members.contains(&pubkey) {
                                members.push(pubkey);
                            }
                        }
                    }
                }
            }
        }
        let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
        let mut display: HashMap<String, String> = HashMap::new();
        for member in members {
            let args = vec![
                "users".to_owned(),
                "get".to_owned(),
                "--pubkey".to_owned(),
                member.clone(),
            ];
            let profiles = self.cli_json(&args, json!([])).await;
            let name = profiles
                .as_array()
                .and_then(|items| items.first())
                .and_then(|profile| {
                    profile
                        .get("display_name")
                        .or_else(|| profile.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let key = name.to_ascii_lowercase();
            let entry = by_name.entry(key.clone()).or_default();
            if !entry.contains(&member) {
                entry.push(member);
            }
            display.entry(key).or_insert(name);
        }
        let mut keys: Vec<String> = by_name.keys().cloned().collect();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        let mut text = content.to_owned();
        let mut found = Vec::new();
        for key in keys {
            let name = match display.get(&key) {
                Some(name) => name,
                None => continue,
            };
            let needle = format!("@{}", name.to_ascii_lowercase());
            let (replaced, matched) = replace_at_mentions(&text, &needle);
            if matched {
                let pubkeys = &by_name[&key];
                if pubkeys.len() == 1 && !found.contains(&pubkeys[0]) {
                    found.push(pubkeys[0].clone());
                }
                text = replaced;
            }
        }
        found
    }

    async fn run_message_send(
        &self,
        args: &[String],
        content: &str,
        mention_pubkeys: &[String],
    ) -> (i32, String, String) {
        let mut with_mentions = args.to_vec();
        for pubkey in mention_pubkeys {
            with_mentions.push("--mention".to_owned());
            with_mentions.push(pubkey.clone());
        }
        let (code, out, err) = self.run_cli(&with_mentions, Some(content)).await;
        if code == 0 {
            return (code, out, err);
        }
        if !mention_pubkeys.is_empty() && err.contains("not channel members") {
            let (retry_code, retry_out, retry_err) = self.run_cli(args, Some(content)).await;
            if retry_code == 0 {
                return (retry_code, retry_out, retry_err);
            }
            let mut current = (retry_code, retry_out, retry_err);
            if let Some(escaped) = escape_unresolved_mention(content, &current.2) {
                let retry = self.run_cli(args, Some(&escaped)).await;
                if retry.0 == 0 {
                    return retry;
                }
                current = retry;
            }
            if current
                .2
                .contains("does not match a current channel member")
                && !self.self_pubkey().is_empty()
            {
                let mut self_args = args.to_vec();
                self_args.push("--mention".to_owned());
                self_args.push(self.self_pubkey());
                return self.run_cli(&self_args, Some(content)).await;
            }
            return current;
        }
        if let Some(escaped) = escape_unresolved_mention(content, &err) {
            let retry = self.run_cli(args, Some(&escaped)).await;
            if retry.0 == 0 {
                return retry;
            }
            if retry.2.contains("does not match a current channel member")
                && !self.self_pubkey().is_empty()
            {
                let mut self_args = args.to_vec();
                self_args.push("--mention".to_owned());
                self_args.push(self.self_pubkey());
                return self.run_cli(&self_args, Some(content)).await;
            }
            return retry;
        }
        if err.contains("does not match a current channel member") && !self.self_pubkey().is_empty()
        {
            let mut self_args = args.to_vec();
            self_args.push("--mention".to_owned());
            self_args.push(self.self_pubkey());
            return self.run_cli(&self_args, Some(content)).await;
        }
        (code, out, err)
    }

    fn send_result(&self, channel_id: &str, code: i32, out: &str, err: &str) -> SendResult {
        if code != 0 {
            let mut result =
                SendResult::failed(cli_error_message(err, code), SendErrorKind::Unknown);
            result.retryable = code == 2;
            return result;
        }
        match parse_send_receipt(out) {
            Ok(event_id) => {
                if let Ok(mut states) = self.inner.channel_state.lock()
                    && let Some(state) = states.get_mut(channel_id)
                {
                    state.mark_seen(&event_id);
                }
                SendResult::ok(Some(event_id))
            }
            Err(error) => SendResult::failed(error, SendErrorKind::BadFormat),
        }
    }

    async fn send_file_attachment(
        &self,
        chat_id: &str,
        path: &Path,
        caption: Option<&str>,
        reply_to: Option<&str>,
    ) -> SendResult {
        if !path.is_file() {
            return SendResult::failed("Media file not found", SendErrorKind::NotFound);
        }
        let path_str = path.to_string_lossy().into_owned();
        if let Some(policy) = &self.inner.media_policy
            && policy
                .validate(&path_str, crate::platform_support::now_seconds())
                .is_none()
        {
            return SendResult::failed(
                "Buzz media path rejected by the media policy",
                SendErrorKind::Forbidden,
            );
        }
        let mut args = vec![
            "messages".to_owned(),
            "send".to_owned(),
            "--channel".to_owned(),
            chat_id.to_owned(),
            "--file".to_owned(),
            path_str,
            "--content".to_owned(),
            "-".to_owned(),
        ];
        args.extend(self.reply_args(reply_to));
        let (code, out, err) = self
            .run_message_send(&args, caption.unwrap_or(""), &[])
            .await;
        let mut result = self.send_result(chat_id, code, &out, &err);
        if !result.success
            && let Some(error) = &mut result.error
        {
            *error = error.replace(
                &path.to_string_lossy().into_owned(),
                &path.file_name().unwrap_or_default().to_string_lossy(),
            );
        }
        result
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn at_mention_boundary(lower: &str, needle: &str, start: usize) -> bool {
    let before_ok = lower[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_word_char(ch) && ch != '@');
    let end = start + needle.len();
    let after_ok = lower[end..]
        .chars()
        .next()
        .is_none_or(|ch| !is_word_char(ch));
    before_ok && after_ok
}

fn word_boundary_after(lower: &str, end: usize) -> bool {
    lower[end..]
        .chars()
        .next()
        .is_none_or(|ch| !ch.is_ascii_alphanumeric())
}

fn hex_boundary_after(lower: &str, end: usize) -> bool {
    lower[end..]
        .chars()
        .next()
        .is_none_or(|ch| !ch.is_ascii_hexdigit())
}

fn contains_at_mention(lower: &str, needle: &str) -> bool {
    let mut offset = 0usize;
    while let Some(index) = lower[offset..].find(needle) {
        let start = offset + index;
        if at_mention_boundary(lower, needle, start) {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn replace_at_mentions(text: &str, needle: &str) -> (String, bool) {
    let lower = text.to_ascii_lowercase();
    let mut output = String::new();
    let mut cursor = 0usize;
    let mut offset = 0usize;
    let mut matched = false;
    while let Some(index) = lower[offset..].find(needle) {
        let start = offset + index;
        let end = start + needle.len();
        if at_mention_boundary(&lower, needle, start) {
            output.push_str(&text[cursor..start]);
            output.push('\u{0}');
            cursor = end;
            matched = true;
        }
        offset = start + 1;
    }
    if !matched {
        return (text.to_owned(), false);
    }
    output.push_str(&text[cursor..]);
    (output, true)
}

fn contains_hex_token(lower: &str, token: &str) -> bool {
    contains_word_token_with(lower, token, |ch| !ch.is_ascii_hexdigit())
}

fn contains_word_token(lower: &str, token: &str) -> bool {
    contains_word_token_with(lower, token, |ch| !ch.is_ascii_alphanumeric())
}

fn contains_word_token_with(lower: &str, token: &str, ok: impl Fn(char) -> bool) -> bool {
    let mut offset = 0usize;
    while let Some(index) = lower[offset..].find(token) {
        let start = offset + index;
        let end = start + token.len();
        let before = lower[..start].chars().next_back().is_none_or(&ok);
        let after = lower[end..].chars().next().is_none_or(&ok);
        if before && after {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn escape_unresolved_mention(content: &str, error: &str) -> Option<String> {
    let regex =
        Regex::new(r"mention '@(?P<name>[^']+)' does not match a current channel member").ok()?;
    let caps = regex.captures(error)?;
    let name = caps.name("name")?.as_str();
    let target = format!("@{name}");
    if !content.contains(&target) {
        return None;
    }
    Some(content.replace(&target, &format!("@{name}\u{200b}")))
}

#[async_trait]
impl Platform for BuzzPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("buzz")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: false,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: None,
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if self.inner.config.relay_url.is_empty() {
            eprintln!("[buzz] BUZZ_RELAY_URL must be set");
            return Ok(false);
        }
        if self.inner.config.cli_path.is_empty() {
            eprintln!("[buzz] buzz CLI binary not found");
            return Ok(false);
        }
        if self.inner.config.private_key.is_empty() {
            eprintln!("[buzz] BUZZ_PRIVATE_KEY must be set");
            return Ok(false);
        }
        if nostr::decode_private_key(&self.inner.config.private_key).is_err() {
            eprintln!("[buzz] invalid Buzz private key");
            return Ok(false);
        }
        let (code, stdout, stderr) = self
            .run_cli(&["users".to_owned(), "get".to_owned()], None)
            .await;
        if code != 0 {
            eprintln!(
                "[buzz] failed to fetch own profile: {}",
                cli_error_message(&stderr, code)
            );
            return Ok(false);
        }
        let profiles = Self::parse_json_list(&stdout);
        let Some(profile) = profiles.first() else {
            eprintln!("[buzz] 'users get' returned no profile");
            return Ok(false);
        };
        let Some(pubkey) = profile
            .get("pubkey")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            eprintln!("[buzz] 'users get' returned no pubkey");
            return Ok(false);
        };
        let display_name = profile
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        self.set_identity(pubkey, &display_name);
        let (code, stdout, stderr) = self
            .run_cli(&["channels".to_owned(), "list".to_owned()], None)
            .await;
        if code != 0 {
            eprintln!(
                "[buzz] failed to list channels: {}",
                cli_error_message(&stderr, code)
            );
            return Ok(false);
        }
        let mut names = HashMap::new();
        let mut meta = HashMap::new();
        for channel in Self::parse_json_list(&stdout) {
            if let Some(channel_id) = channel.get("channel_id").and_then(Value::as_str) {
                names.insert(
                    channel_id.to_owned(),
                    channel
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(channel_id)
                        .to_owned(),
                );
                meta.insert(channel_id.to_owned(), channel);
            }
        }
        *self
            .inner
            .channel_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
        *self
            .inner
            .channel_meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = meta;
        let watch: Vec<String> = if !self.inner.config.channels.is_empty() {
            self.inner.config.channels.clone()
        } else {
            self.inner
                .channel_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .keys()
                .cloned()
                .collect()
        };
        if watch.is_empty() {
            eprintln!("[buzz] no Buzz channels to watch");
            return Ok(false);
        }
        for channel_id in &watch {
            self.seed_channel(channel_id, "group").await;
        }
        self.discover_dms(true).await;
        if self.inner.config.transport == "poll" {
            self.spawn_poll_loop();
            self.inner.connected.store(true, Ordering::SeqCst);
            return Ok(true);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self
            .inner
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
        self.websocket_loop().await;
        let authenticated = tokio::time::timeout(Duration::from_secs(6), rx)
            .await
            .ok()
            .and_then(|result| result.ok())
            .unwrap_or(false);
        if authenticated {
            self.inner.connected.store(true, Ordering::SeqCst);
            Ok(true)
        } else if self.inner.config.transport == "websocket" {
            eprintln!("[buzz] Buzz WebSocket transport did not authenticate");
            self.disconnect().await?;
            Ok(false)
        } else {
            self.spawn_poll_loop();
            self.inner.connected.store(true, Ordering::SeqCst);
            Ok(true)
        }
    }

    async fn disconnect(&self) -> Result<()> {
        self.inner.connected.store(false, Ordering::SeqCst);
        if let Some(stop) = self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbound);
        shutdown.cancelled().await;
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::failed("Empty message", SendErrorKind::BadFormat);
        }
        let meta = metadata.cloned().unwrap_or(Value::Null);
        let anchor = meta
            .get("thread_id")
            .and_then(Value::as_str)
            .or_else(|| meta.get("reply_to_message_id").and_then(Value::as_str))
            .or(reply_to);
        let mut args = vec![
            "messages".to_owned(),
            "send".to_owned(),
            "--channel".to_owned(),
            chat_id.to_owned(),
            "--content".to_owned(),
            "-".to_owned(),
        ];
        args.extend(self.reply_args(anchor));
        let mentions = self.mention_pubkeys_for(chat_id, content).await;
        let (code, out, err) = self.run_message_send(&args, content, &mentions).await;
        let result = self.send_result(chat_id, code, &out, &err);
        if result.success
            && let Some(event_id) = &result.message_id
        {
            let snippet: String = content.chars().take(500).collect();
            if let Ok(mut states) = self.inner.channel_state.lock()
                && let Some(state) = states.get_mut(chat_id)
            {
                state
                    .event_meta
                    .insert(event_id.clone(), (self.self_pubkey(), snippet));
            }
        }
        result
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        if message_id.is_empty() {
            return SendResult::failed("Buzz edit needs a message id", SendErrorKind::BadFormat);
        }
        if content.is_empty() {
            return SendResult::failed("Empty message", SendErrorKind::BadFormat);
        }
        let args = vec![
            "messages".to_owned(),
            "edit".to_owned(),
            "--event".to_owned(),
            message_id.to_owned(),
            format!("--content={content}"),
        ];
        let (code, out, err) = self.run_cli(&args, None).await;
        if code != 0 {
            let mut result =
                SendResult::failed(cli_error_message(&err, code), SendErrorKind::Unknown);
            result.retryable = code == 2;
            return result;
        }
        let data: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        if let Some(event_id) = data.get("event_id").and_then(Value::as_str)
            && let Ok(mut states) = self.inner.channel_state.lock()
            && let Some(state) = states.get_mut(chat_id)
        {
            state.mark_seen(event_id);
        }
        let accepted = data
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if accepted {
            SendResult::ok(Some(message_id.to_owned()))
        } else {
            SendResult::failed("Buzz edit was not accepted", SendErrorKind::Unknown)
        }
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        if message_id.is_empty() {
            return false;
        }
        let args = vec![
            "messages".to_owned(),
            "delete".to_owned(),
            "--event".to_owned(),
            message_id.to_owned(),
        ];
        let (code, out, _) = self.run_cli(&args, None).await;
        if code != 0 {
            return false;
        }
        let Ok(data) = serde_json::from_str::<Value>(&out) else {
            return true;
        };
        if let Some(event_id) = data.get("event_id").and_then(Value::as_str)
            && let Ok(mut states) = self.inner.channel_state.lock()
            && let Some(state) = states.get_mut(chat_id)
        {
            state.mark_seen(event_id);
        }
        data.get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    async fn react(&self, _chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        if emoji.is_empty() || message_id.is_empty() {
            return SendResult::failed(
                "Buzz reaction needs message id and emoji",
                SendErrorKind::BadFormat,
            );
        }
        let args = vec![
            "reactions".to_owned(),
            "add".to_owned(),
            "--event".to_owned(),
            message_id.to_owned(),
            "--emoji".to_owned(),
            emoji.to_owned(),
        ];
        let (code, _, err) = self.run_cli(&args, None).await;
        if code == 0 {
            SendResult::ok(Some(message_id.to_owned()))
        } else {
            SendResult::failed(cli_error_message(&err, code), SendErrorKind::Unknown)
        }
    }

    async fn remove_reaction(&self, _chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        if emoji.is_empty() || message_id.is_empty() {
            return SendResult::failed(
                "Buzz reaction needs message id and emoji",
                SendErrorKind::BadFormat,
            );
        }
        let args = vec![
            "reactions".to_owned(),
            "remove".to_owned(),
            "--event".to_owned(),
            message_id.to_owned(),
            "--emoji".to_owned(),
            emoji.to_owned(),
        ];
        let (code, _, err) = self.run_cli(&args, None).await;
        if code == 0 {
            SendResult::ok(Some(message_id.to_owned()))
        } else {
            SendResult::failed(cli_error_message(&err, code), SendErrorKind::Unknown)
        }
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        if media.location.starts_with("http://") || media.location.starts_with("https://") {
            let text = match caption.filter(|text| !text.trim().is_empty()) {
                Some(caption) => format!("{caption}\n{}", media.location),
                None => media.location.clone(),
            };
            return self.send(chat_id, &text, None, None).await;
        }
        let path = PathBuf::from(&media.location);
        self.send_file_attachment(chat_id, &path, caption, None)
            .await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let name = self
            .inner
            .channel_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned();
        let chat_type = self
            .inner
            .channel_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .map_or("group".to_owned(), |state| state.chat_type.clone());
        json!({"name": name.unwrap_or_else(|| chat_id.to_owned()), "type": chat_type, "chat_id": chat_id})
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "buzz",
        "Buzz",
        PlatformSource::Builtin,
        &["BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = BuzzConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[buzz] relay_url and private_key are required");
                return None;
            }
            if parsed.cli_path.is_empty() {
                eprintln!("[buzz] buzz CLI binary not found");
                return None;
            }
            match BuzzPlatform::new(parsed, None) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[buzz] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_buzz_uuid)
}

#[cfg(all(test, unix))]
mod tests;
