//! WhatsApp (Baileys bridge) adapter, ported from upstream `plugins/platforms/whatsapp/adapter.py`
//! and `gateway/platforms/whatsapp_common.py`.
//!
//! The Node.js bridge owns WhatsApp Web; this adapter authenticates over loopback HTTP using a
//! persisted per-session token (`/auth-proof` HMAC challenge then bearer `/health`), long-polls
//! `/messages`, and posts sends/edits/media/polls/typing/read receipts back. Covers WhatsApp
//! markdown conversion with reply-prefix-aware chunking, JID/mention normalization, broadcast
//! filtering, DM/group policies (`open` requires allow-all opt-in, `allowlist` matches JIDs and
//! LID aliases, `disabled`, `pairing`), group mention gating/free-response chats, quoted-reply
//! media with cache-root path allowlisting, owner-reply tagging, worker-side read receipts and
//! a deterministic `poll_once` seam. Spawning/reaping the Node bridge, npm install, bridge
//! ownership locks, WebSocket relay transport, document-text inlining and native polls beyond
//! clarify fallbacks remain documented gaps.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use regex::Regex;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::codec::{constant_time_eq, hex, hmac_sha256};
use crate::media::{self, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
    format_clarify_prompt,
};
use crate::platform_support::{
    classify_http_error, extra_bool, extra_text, parse_csv, redact_secret,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_BRIDGE_PORT: u16 = 3000;
pub const DEFAULT_BRIDGE_HOST: &str = "127.0.0.1";
pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const DEFAULT_REPLY_PREFIX: &str = "☤ *Hermes Agent*\n────────────\n";
pub const MAX_TEXT_INJECT_BYTES: usize = 100 * 1024;
const SYSTEM_BYPASS_PREFIXES: [&str; 4] = ["⚡", "⏳", "⏩", "💾"];

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("WHATSAPP_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("WHATSAPP_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct WhatsAppBridgeConfig {
    pub bridge_url: String,
    pub bridge_host: String,
    pub bridge_port: u16,
    pub bridge_token: String,
    pub session_path: PathBuf,
    pub profile_root: Option<PathBuf>,
    pub dm_policy: String,
    pub group_policy: String,
    pub allow_from: Vec<String>,
    pub group_allow_from: Vec<String>,
    pub allow_all_users: bool,
    pub require_mention: bool,
    pub mention_patterns: Vec<Regex>,
    pub free_response_chats: Vec<String>,
    pub send_read_receipts: bool,
    pub reply_prefix: Option<String>,
    pub mode: String,
    pub max_message_length: usize,
    pub poll_interval_ms: u64,
    pub bridge_health_timeout_ms: u64,
}

impl Default for WhatsAppBridgeConfig {
    fn default() -> Self {
        Self {
            bridge_url: String::new(),
            bridge_host: DEFAULT_BRIDGE_HOST.to_owned(),
            bridge_port: DEFAULT_BRIDGE_PORT,
            bridge_token: String::new(),
            session_path: PathBuf::new(),
            profile_root: None,
            dm_policy: "pairing".to_owned(),
            group_policy: "pairing".to_owned(),
            allow_from: Vec::new(),
            group_allow_from: Vec::new(),
            allow_all_users: false,
            require_mention: false,
            mention_patterns: Vec::new(),
            free_response_chats: Vec::new(),
            send_read_receipts: false,
            reply_prefix: None,
            mode: "self-chat".to_owned(),
            max_message_length: MAX_MESSAGE_LENGTH,
            poll_interval_ms: 1000,
            bridge_health_timeout_ms: 5000,
        }
    }
}

fn select_allowlist(
    extra: &BTreeMap<String, Value>,
    config_keys: &[&str],
    env_keys: &[&str],
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    for key in config_keys {
        if let Some(value) = extra.get(*key) {
            return parse_allow_list(value);
        }
    }
    for key in env_keys {
        if let Some(raw) = env(key).filter(|value| !value.trim().is_empty()) {
            return parse_csv(&raw);
        }
    }
    Vec::new()
}

fn parse_allow_list(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => parse_csv(text),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|item| !item.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

impl WhatsAppBridgeConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let profile_root = extra
            .get("profile_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let session_path = extra
            .get("session_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                profile_root
                    .clone()
                    .unwrap_or_else(|| {
                        let home = env("HOME").unwrap_or_else(|| ".".to_owned());
                        PathBuf::from(home).join(".hermes")
                    })
                    .join("platforms")
                    .join("whatsapp")
                    .join("session")
            });
        let bridge_url = extra_text(extra, "bridge_url", "WHATSAPP_BRIDGE_URL", env)
            .map(|value| value.trim_end_matches('/').to_owned())
            .unwrap_or_default();
        let bridge_port = extra_text(extra, "bridge_port", "WHATSAPP_BRIDGE_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.bridge_port);
        let dm_policy = extra_text(extra, "dm_policy", "WHATSAPP_DM_POLICY", env)
            .unwrap_or_else(|| defaults.dm_policy.clone())
            .to_ascii_lowercase();
        let group_policy = extra_text(extra, "group_policy", "WHATSAPP_GROUP_POLICY", env)
            .unwrap_or_else(|| defaults.group_policy.clone())
            .to_ascii_lowercase();
        let require_mention = match extra.get("require_mention") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => {
                matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes" | "on"
                )
            }
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            None => env("WHATSAPP_REQUIRE_MENTION")
                .map(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes" | "on"
                    )
                })
                .unwrap_or(false),
            _ => false,
        };
        let mention_patterns = if extra.contains_key("mention_patterns") {
            crate::platform_support::compile_mention_patterns(extra.get("mention_patterns"))
        } else if let Some(raw) = env("WHATSAPP_MENTION_PATTERNS") {
            crate::platform_support::compile_mention_patterns(Some(&Value::String(raw)))
        } else {
            Vec::new()
        };
        let free_response_chats = if let Some(value) = extra.get("free_response_chats") {
            let parsed = parse_allow_list(value);
            if !parsed.is_empty() || !matches!(value, Value::String(text) if text.trim().is_empty())
            {
                parsed
            } else {
                env("WHATSAPP_FREE_RESPONSE_CHATS")
                    .map(|raw| parse_csv(&raw))
                    .unwrap_or_default()
            }
        } else {
            env("WHATSAPP_FREE_RESPONSE_CHATS")
                .map(|raw| parse_csv(&raw))
                .unwrap_or_default()
        };
        let send_read_receipts = extra_bool(
            extra,
            "send_read_receipts",
            "WHATSAPP_SEND_READ_RECEIPTS",
            defaults.send_read_receipts,
            env,
        );
        let reply_prefix = if let Some(value) = extra.get("reply_prefix") {
            value.as_str().map(str::to_owned)
        } else {
            env("WHATSAPP_REPLY_PREFIX")
        };
        let mode = extra_text(extra, "mode", "WHATSAPP_MODE", env)
            .unwrap_or_else(|| defaults.mode.clone());
        Self {
            bridge_url,
            bridge_host: extra_text(extra, "bridge_host", "WHATSAPP_BRIDGE_HOST", env)
                .unwrap_or_else(|| defaults.bridge_host.clone()),
            bridge_port,
            bridge_token: extra_text(extra, "bridge_token", "HERMES_WHATSAPP_BRIDGE_TOKEN", env)
                .unwrap_or_default(),
            session_path,
            profile_root,
            dm_policy,
            group_policy,
            allow_from: select_allowlist(
                extra,
                &["allow_from", "allowFrom"],
                &["WHATSAPP_ALLOWED_USERS", "WHATSAPP_ALLOW_FROM"],
                env,
            ),
            group_allow_from: select_allowlist(
                extra,
                &["group_allow_from", "groupAllowFrom"],
                &["WHATSAPP_GROUP_ALLOWED_USERS", "WHATSAPP_GROUP_ALLOW_FROM"],
                env,
            ),
            allow_all_users: extra_bool(
                extra,
                "allow_all_users",
                "WHATSAPP_ALLOW_ALL_USERS",
                false,
                env,
            ),
            require_mention,
            mention_patterns,
            free_response_chats,
            send_read_receipts,
            reply_prefix,
            mode,
            max_message_length: extra_text(
                extra,
                "max_message_length",
                "WHATSAPP_MAX_MESSAGE_LENGTH",
                env,
            )
            .and_then(|raw| raw.parse::<usize>().ok())
            .map_or(defaults.max_message_length, |value| value.max(1)),
            poll_interval_ms: extra_text(
                extra,
                "poll_interval_ms",
                "WHATSAPP_POLL_INTERVAL_MS",
                env,
            )
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(defaults.poll_interval_ms),
            bridge_health_timeout_ms: extra_text(
                extra,
                "bridge_health_timeout_ms",
                "WHATSAPP_BRIDGE_HEALTH_TIMEOUT_MS",
                env,
            )
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(defaults.bridge_health_timeout_ms),
        }
    }

    pub fn base_url(&self) -> String {
        if !self.bridge_url.is_empty() {
            self.bridge_url.clone()
        } else {
            format!("http://{}:{}", self.bridge_host, self.bridge_port)
        }
    }
}

pub fn normalize_whatsapp_identifier(value: &str) -> String {
    let normalized = value.trim().to_owned();
    let normalized = normalized.strip_prefix('+').unwrap_or(&normalized);
    let normalized = normalized.split(':').next().unwrap_or("");
    normalized.split('@').next().unwrap_or("").to_owned()
}

pub fn to_whatsapp_jid(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let mut normalized = value.trim().to_owned();
    if normalized.contains(':') && normalized.contains('@') {
        let (prefix, domain) = normalized.split_once('@').unwrap_or((&normalized, ""));
        let user = prefix.split_once(':').map_or(prefix, |(user, _)| user);
        normalized = format!("{user}@{domain}");
    }
    if normalized.contains('@') {
        return normalized;
    }
    let bare = Regex::new(r"^\+?[\d\s().\-]+$").unwrap();
    if bare.is_match(&normalized) {
        let digits: String = normalized
            .chars()
            .filter(|ch| ch.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            return format!("{digits}@s.whatsapp.net");
        }
    }
    normalized
}

pub fn normalize_whatsapp_mention_jid(value: &str) -> String {
    let jid = to_whatsapp_jid(value);
    let Some((user, domain)) = jid.split_once('@') else {
        return String::new();
    };
    if !user.is_empty()
        && user.chars().all(|ch| ch.is_ascii_digit())
        && matches!(domain, "s.whatsapp.net" | "lid")
    {
        jid
    } else {
        String::new()
    }
}

pub fn normalize_device_id(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(at) = trimmed.find('@')
        && let Some(colon) = trimmed[..at].find(':')
        && colon + 1 < at
        && trimmed[colon + 1..at].chars().all(|ch| ch.is_ascii_digit())
    {
        return format!("{}{}", &trimmed[..colon], &trimmed[at..]);
    }
    trimmed.to_owned()
}

pub fn is_broadcast_chat(chat_id: &str) -> bool {
    let lower = chat_id.trim().to_ascii_lowercase();
    lower == "status@broadcast" || lower.ends_with("@broadcast") || lower.ends_with("@newsletter")
}

fn expand_whatsapp_aliases(identifier: &str, session_dir: &Path) -> HashSet<String> {
    let normalized = normalize_whatsapp_identifier(identifier);
    let mut resolved = HashSet::new();
    if normalized.is_empty() {
        return resolved;
    }
    let mut queue = VecDeque::from([normalized]);
    let safe = Regex::new(r"^[A-Za-z0-9@.+\-]+$").unwrap();
    while let Some(current) = queue.pop_front() {
        if current.is_empty() || resolved.contains(&current) || !safe.is_match(&current) {
            continue;
        }
        resolved.insert(current.clone());
        for suffix in ["", "_reverse"] {
            let path = session_dir.join(format!("lid-mapping-{current}{suffix}.json"));
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            let mapped = value
                .as_str()
                .map(normalize_whatsapp_identifier)
                .unwrap_or_default();
            if !mapped.is_empty() && !resolved.contains(&mapped) {
                queue.push_back(mapped);
            }
        }
    }
    resolved
}

pub fn matches_allowlist(candidate: &str, allow: &[String], session_dir: &Path) -> bool {
    if allow.is_empty() {
        return false;
    }
    if allow.iter().any(|entry| entry == candidate) {
        return true;
    }
    let candidate_aliases = expand_whatsapp_aliases(candidate, session_dir);
    if candidate_aliases.is_empty() {
        return false;
    }
    allow.iter().any(|entry| {
        entry == "*"
            || candidate_aliases.contains(&normalize_whatsapp_identifier(entry))
            || !expand_whatsapp_aliases(entry, session_dir).is_disjoint(&candidate_aliases)
    })
}

fn strip_placeholders(
    mut text: String,
    pattern: &Regex,
    tag: &str,
    saved: &mut Vec<String>,
) -> String {
    let mut index = 0usize;
    while let Some(found) = pattern.find(&text) {
        let placeholder = format!("\u{0}{tag}{index}\u{0}");
        let matched = found.as_str().to_owned();
        text.replace_range(found.start()..found.end(), &placeholder);
        saved.push(matched);
        index += 1;
    }
    text
}

fn restore_placeholders(mut text: String, tag: &str, saved: &[String]) -> String {
    for (index, original) in saved.iter().enumerate() {
        text = text.replace(&format!("\u{0}{tag}{index}\u{0}"), original);
    }
    text
}

/// Convert markdown to WhatsApp syntax (`*bold*`, `_italic_`, `~strike~`, code preserved).
pub fn format_message(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let invisible = Regex::new(r"[\u{200b}\u{2060}\u{2063}\u{feff}]").unwrap();
    let odd_space =
        Regex::new(r"[\u{00a0}\u{1680}\u{180e}\u{2000}-\u{200a}\u{202f}\u{205f}\u{3000}]").unwrap();
    let mut text = odd_space
        .replace_all(&invisible.replace_all(content, ""), " ")
        .into_owned();
    let mut fences = Vec::new();
    text = strip_placeholders(
        text,
        &Regex::new(r"```[\s\S]*?```").unwrap(),
        "FENCE",
        &mut fences,
    );
    let mut codes = Vec::new();
    text = strip_placeholders(text, &Regex::new(r"`[^`\n]+`").unwrap(), "CODE", &mut codes);
    let mut bolds = Vec::new();
    text = strip_placeholders(
        text,
        &Regex::new(r"\*\*(.+?)\*\*").unwrap(),
        "BOLD",
        &mut bolds,
    );
    text = Regex::new(r"\*([^*\n]+)\*")
        .unwrap()
        .replace_all(&text, "_${1}_")
        .into_owned();
    for (index, original) in bolds.iter().enumerate() {
        let inner = original.trim_matches('*');
        text = text.replace(&format!("\u{0}BOLD{index}\u{0}"), &format!("*{inner}*"));
    }
    text = Regex::new(r"__(.+?)__")
        .unwrap()
        .replace_all(&text, "*$1*")
        .into_owned();
    text = Regex::new(r"~~(.+?)~~")
        .unwrap()
        .replace_all(&text, "~$1~")
        .into_owned();
    let header = Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap();
    text = header
        .replace_all(&text, |caps: &regex::Captures| {
            let mut inner = caps[1].trim().to_owned();
            while inner.len() > 1 && inner.starts_with('*') && inner.ends_with('*') {
                inner = inner[1..inner.len() - 1].trim().to_owned();
            }
            format!("*{inner}*")
        })
        .into_owned();
    text = Regex::new(r"\[([^\]]+)\]\(([^)]+)\)")
        .unwrap()
        .replace_all(&text, "$1 ($2)")
        .into_owned();
    text = restore_placeholders(text, "CODE", &codes);
    restore_placeholders(text, "FENCE", &fences)
}

fn bridge_media_type(file_path: &str, is_voice: bool, force_document: bool) -> &'static str {
    if force_document {
        return "document";
    }
    if is_voice {
        return "audio";
    }
    match Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" | "png" | "webp" | "gif" => "image",
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "3gp" => "video",
        "ogg" | "opus" | "mp3" | "wav" | "m4a" | "flac" => "audio",
        _ => "document",
    }
}

pub fn bridge_auth_proof(token: &str, challenge: &str) -> String {
    hex(&hmac_sha256(token.as_bytes(), challenge.as_bytes()))
}

fn write_private_token(path: &Path, token: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temporary, token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, path)
}

pub fn load_or_create_bridge_token(session_path: &Path, rotate: bool) -> std::io::Result<String> {
    let token_path = session_path.join(".bridge-token");
    if !rotate && let Ok(existing) = std::fs::read_to_string(&token_path) {
        let existing = existing.trim().to_owned();
        if existing.len() >= 32 {
            return Ok(existing);
        }
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    write_private_token(&token_path, &token)?;
    Ok(token)
}

pub fn read_bridge_token(session_path: &Path) -> String {
    std::fs::read_to_string(session_path.join(".bridge-token"))
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

struct WhatsAppInner {
    config: WhatsAppBridgeConfig,
    client: reqwest::Client,
    connected: AtomicBool,
    fatal: Mutex<Option<(String, String, bool)>>,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    media_policy: Option<MediaPolicy>,
    sent_media: Mutex<VecDeque<(String, String)>>,
    token: Mutex<String>,
}

pub struct WhatsAppBridgePlatform {
    inner: Arc<WhatsAppInner>,
}

impl WhatsAppBridgePlatform {
    pub fn new(config: WhatsAppBridgeConfig) -> Result<Self> {
        let client = crate::proxy::client_builder("WHATSAPP_PROXY", None)
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the WhatsApp bridge HTTP client")?;
        let media_policy = config
            .profile_root
            .as_ref()
            .map(|root| MediaPolicy::from_profile(root));
        let token = config.bridge_token.clone();
        Ok(Self {
            inner: Arc::new(WhatsAppInner {
                config,
                client,
                connected: AtomicBool::new(false),
                fatal: Mutex::default(),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                media_policy,
                sent_media: Mutex::new(VecDeque::new()),
                token: Mutex::new(token),
            }),
        })
    }

    pub fn config(&self) -> &WhatsAppBridgeConfig {
        &self.inner.config
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) -> bool {
        *self
            .inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), message.into(), retryable));
        false
    }

    fn token(&self) -> String {
        self.inner
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn redact(&self, text: &str) -> String {
        redact_secret(text, &self.token())
    }

    fn url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.inner.config.base_url(),
            path.trim_start_matches('/')
        )
    }

    fn open_dm_opted_in(&self) -> bool {
        self.inner.config.allow_all_users
    }

    pub fn dm_intake_allowed(&self, sender_id: &str) -> bool {
        let principal = sender_id.trim();
        if principal.is_empty() {
            return false;
        }
        match self.inner.config.dm_policy.as_str() {
            "pairing" => true,
            "allowlist" => matches_allowlist(
                principal,
                &self.inner.config.allow_from,
                &self.inner.config.session_path,
            ),
            "open" => self.open_dm_opted_in(),
            _ => false,
        }
    }

    pub fn is_group_allowed(&self, chat_id: &str) -> bool {
        match self.inner.config.group_policy.as_str() {
            "allowlist" => matches_allowlist(
                chat_id,
                &self.inner.config.group_allow_from,
                &self.inner.config.session_path,
            ),
            "open" => true,
            _ => false,
        }
    }

    fn bot_ids(data: &Value) -> HashSet<String> {
        data.get("botIds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(normalize_device_id)
                    .filter(|id| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn message_is_reply_to_bot(data: &Value) -> bool {
        let participant = normalize_device_id(
            data.get("quotedParticipant")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        !participant.is_empty() && Self::bot_ids(data).contains(&participant)
    }

    fn message_mentions_bot(&self, data: &Value) -> bool {
        let bot_ids = Self::bot_ids(data);
        if bot_ids.is_empty() {
            return false;
        }
        let mentioned: HashSet<String> = data
            .get("mentionedIds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(normalize_device_id)
                    .collect()
            })
            .unwrap_or_default();
        if !bot_ids.is_disjoint(&mentioned) {
            return true;
        }
        let body = data
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        bot_ids.iter().any(|bot_id| {
            let bare = bot_id.split('@').next().unwrap_or("").to_ascii_lowercase();
            !bare.is_empty() && (body.contains(&format!("@{bare}")) || body.contains(&bare))
        })
    }

    fn message_matches_mentions(&self, data: &Value) -> bool {
        let body = data.get("body").and_then(Value::as_str).unwrap_or("");
        self.inner
            .config
            .mention_patterns
            .iter()
            .any(|pattern| pattern.is_match(body))
    }

    fn clean_bot_mention_text(&self, text: &str, data: &Value) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut cleaned = text.to_owned();
        for bot_id in Self::bot_ids(data) {
            let bare = bot_id.split('@').next().unwrap_or("");
            if bare.is_empty() {
                continue;
            }
            if let Ok(pattern) = Regex::new(&format!(r"@{bare}\b[,:\-]*\s*")) {
                cleaned = pattern.replace_all(&cleaned, "").into_owned();
            }
        }
        let trimmed = cleaned.trim().to_owned();
        if trimmed.is_empty() {
            text.to_owned()
        } else {
            trimmed
        }
    }

    pub fn should_process_message(&self, data: &Value) -> bool {
        self.should_process_message_spoken(data, false)
    }

    pub fn should_process_message_spoken(&self, data: &Value, spoken_mention: bool) -> bool {
        let chat_id = data.get("chatId").and_then(Value::as_str).unwrap_or("");
        if is_broadcast_chat(chat_id) {
            return false;
        }
        if data.get("isGroup").and_then(Value::as_bool) != Some(true) {
            let sender = data
                .get("senderId")
                .or_else(|| data.get("from"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return self.dm_intake_allowed(sender);
        }
        if !self.is_group_allowed(chat_id) {
            return false;
        }
        if self
            .inner
            .config
            .free_response_chats
            .iter()
            .any(|chat| chat == chat_id)
            || !self.inner.config.require_mention
        {
            return true;
        }
        let body = data.get("body").and_then(Value::as_str).unwrap_or("");
        body.trim_start().starts_with('/')
            || Self::message_is_reply_to_bot(data)
            || self.message_mentions_bot(data)
            || spoken_mention
            || self.message_matches_mentions(data)
    }

    fn effective_reply_prefix(&self) -> String {
        if self.inner.config.mode != "self-chat" {
            return String::new();
        }
        if let Some(prefix) = &self.inner.config.reply_prefix {
            return prefix.replace("\\n", "\n");
        }
        DEFAULT_REPLY_PREFIX.to_owned()
    }

    pub fn outgoing_chunk_limit(&self) -> usize {
        self.inner
            .config
            .max_message_length
            .saturating_sub(self.effective_reply_prefix().chars().count())
            .max(1024)
    }

    fn is_interim_send(content: &str, metadata: Option<&Value>) -> bool {
        if metadata
            .and_then(|value| value.get("_interim_send"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        SYSTEM_BYPASS_PREFIXES
            .iter()
            .any(|prefix| content.starts_with(prefix))
    }

    fn classify_bridge_message(data: &Value) -> MessageType {
        let media_type = data
            .get("mediaType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if media_type == "sticker" {
            return MessageType::Sticker;
        }
        if media_type == "location" || media_type == "live_location" {
            return MessageType::Text;
        }
        if data.get("hasMedia").and_then(Value::as_bool) != Some(true) {
            return MessageType::Text;
        }
        for (needle, kind) in [
            ("image", MessageType::Photo),
            ("video", MessageType::Video),
            ("ptt", MessageType::Voice),
            ("audio", MessageType::Audio),
        ] {
            if media_type.contains(needle) {
                return kind;
            }
        }
        MessageType::Document
    }

    fn allowed_bridge_path(&self, path: &str) -> bool {
        let Some(root) = &self.inner.config.profile_root else {
            return false;
        };
        let Ok(canonical) = Path::new(path).canonicalize() else {
            return false;
        };
        let cache_root = root.join("cache");
        let Ok(cache_root) = cache_root.canonicalize() else {
            return false;
        };
        canonical.starts_with(&cache_root)
    }

    fn media_info(kind: MessageType) -> (&'static str, &'static str) {
        match kind {
            MessageType::Photo => ("image", "image/jpeg"),
            MessageType::Voice => ("audio", "audio/ogg"),
            MessageType::Audio => ("audio", "audio/mpeg"),
            MessageType::Video => ("video", "video/mp4"),
            _ => ("document", ""),
        }
    }

    async fn collect_bridge_media(
        &self,
        data: &Value,
        msg_type: MessageType,
    ) -> Vec<MediaAttachment> {
        let label = Self::media_info(msg_type);
        let default_mime = label.1;
        let bridge_mime = data
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let mut accepted = Vec::new();
        for url in data
            .get("mediaUrls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(url) = url.as_str() else { continue };
            let mime = if !bridge_mime.is_empty() {
                bridge_mime.clone()
            } else if msg_type == MessageType::Document {
                "application/octet-stream".to_owned()
            } else {
                default_mime.to_owned()
            };
            if url.starts_with("http://") || url.starts_with("https://") {
                if matches!(
                    msg_type,
                    MessageType::Photo | MessageType::Voice | MessageType::Audio
                ) && let Some(root) = &self.inner.config.profile_root
                {
                    let policy = crate::media::FetchPolicy {
                        max_bytes: 32 * 1024 * 1024,
                        ..crate::media::FetchPolicy::default()
                    };
                    if let Ok(fetched) =
                        media::fetch_media(&self.inner.client, url, None, &policy).await
                    {
                        let (media_kind, ext) = match msg_type {
                            MessageType::Photo => (MediaKind::Image, ".jpg"),
                            _ => (MediaKind::Audio, ".ogg"),
                        };
                        if let Ok(path) =
                            media::cache_media_bytes(root, media_kind, ext, &fetched.bytes)
                        {
                            accepted.push(MediaAttachment {
                                kind: msg_type,
                                location: path.to_string_lossy().into_owned(),
                                mime_type: Some(mime),
                                file_name: None,
                            });
                        }
                    }
                }
            } else if url.starts_with('/') || Path::new(url).is_absolute() {
                if self.allowed_bridge_path(url) {
                    accepted.push(MediaAttachment {
                        kind: msg_type,
                        location: url.to_owned(),
                        mime_type: Some(mime),
                        file_name: Path::new(url)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned),
                    });
                }
            } else {
                accepted.push(MediaAttachment {
                    kind: msg_type,
                    location: url.to_owned(),
                    mime_type: Some("unknown".to_owned()),
                    file_name: None,
                });
            }
        }
        accepted
    }

    pub async fn build_message_event(&self, data: &Value) -> Option<MessageEvent> {
        if !self.should_process_message(data) {
            return None;
        }
        let msg_type = Self::classify_bridge_message(data);
        let chat_id = data
            .get("chatId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if chat_id.is_empty() {
            return None;
        }
        let is_group = data.get("isGroup").and_then(Value::as_bool) == Some(true);
        let sender_id = data
            .get("senderId")
            .or_else(|| data.get("from"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut source = SessionSource::new(PlatformId::new("whatsapp"), chat_id.clone());
        source.chat_name = data
            .get("chatName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        source.chat_type = if is_group {
            ChatType::Group
        } else {
            ChatType::Dm
        };
        source.user_id = (!sender_id.is_empty()).then(|| sender_id.clone());
        source.user_name = data
            .get("senderName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        source.message_id = data
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut body = data
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if is_group {
            body = self.clean_bot_mention_text(&body, data);
        }
        let mut media = self.collect_bridge_media(data, msg_type).await;
        if msg_type == MessageType::Voice
            && !media.is_empty()
            && body.trim().eq_ignore_ascii_case("[ptt received]")
        {
            body.clear();
        }
        let quoted = data.get("hasQuotedMessage").and_then(Value::as_bool) == Some(true);
        let raw_reply_id =
            data.get("quotedMessageId")
                .filter(|_| quoted)
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                });
        if quoted {
            let quoted_type = data
                .get("quotedMediaType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mime = match quoted_type {
                "image" => "image/jpeg",
                "video" | "gif" => "video/mp4",
                "audio" | "ptt" => "audio/ogg",
                "sticker" => "image/webp",
                _ => "application/octet-stream",
            };
            for path in data
                .get("quotedMediaUrls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Some(path) = path.as_str()
                    && (path.starts_with('/') || Path::new(path).is_absolute())
                    && self.allowed_bridge_path(path)
                {
                    media.push(MediaAttachment {
                        kind: match quoted_type {
                            "image" | "sticker" => MessageType::Photo,
                            "ptt" | "audio" => MessageType::Voice,
                            "video" | "gif" => MessageType::Video,
                            _ => MessageType::Document,
                        },
                        location: path.to_owned(),
                        mime_type: Some(mime.to_owned()),
                        file_name: None,
                    });
                }
            }
        }
        if msg_type == MessageType::Document
            && !media.is_empty()
            && !body.starts_with('/')
            && let Some(path) = media.first().map(|item| item.location.clone())
            && self.allowed_bridge_path(&path)
        {
            let extension = Path::new(&path)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let text_exts = [
                "txt", "md", "csv", "json", "xml", "yaml", "yml", "log", "py", "js", "ts", "html",
                "css",
            ];
            if text_exts.contains(&extension.as_str())
                && let Ok(bytes) = std::fs::read(&path)
                && bytes.len() <= MAX_TEXT_INJECT_BYTES
            {
                let content = String::from_utf8_lossy(&bytes);
                let name = Path::new(&path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("file")
                    .to_owned();
                let injection = format!("[Content of {name}]:\n{content}");
                body = if body.is_empty() {
                    injection
                } else {
                    format!("{injection}\n\n{body}")
                };
            }
        }
        if data.get("fromOwner").and_then(Value::as_bool) == Some(true)
            && !body.starts_with("[owner reply] ")
        {
            body = format!("[owner reply] {body}");
        }
        let mut event = MessageEvent {
            text: body,
            message_type: msg_type,
            source,
            message_id: data
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            media,
            reply_to_message_id: raw_reply_id.clone(),
            reply_to_text: data
                .get("quotedText")
                .and_then(Value::as_str)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty()),
            reply_to_is_own_message: quoted && Self::message_is_reply_to_bot(data),
            channel_prompt: None,
            timestamp: data
                .get("timestamp")
                .and_then(Value::as_f64)
                .filter(|timestamp| *timestamp > 0.0),
            admission_seq: None,
        };
        if event.text.starts_with('/') {
            event.message_type = MessageType::Command;
        }
        Some(event)
    }

    async fn bridge_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> std::result::Result<Value, (String, SendErrorKind)> {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return Err(("Not connected".to_owned(), SendErrorKind::Transient));
        }
        let mut request = self
            .inner
            .client
            .request(method, self.url(path))
            .bearer_auth(self.token())
            .timeout(timeout);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| (self.redact(&error.to_string()), classify_http_error(&error)))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if status == StatusCode::OK {
            return Ok(serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({})));
        }
        Err((
            self.redact(&if text.is_empty() {
                format!("HTTP {}", status.as_u16())
            } else {
                text
            }),
            crate::platform_support::classify_status(status.as_u16()),
        ))
    }

    async fn post_bridge_message(
        &self,
        path: &str,
        payload: Value,
        timeout: Duration,
    ) -> SendResult {
        match self
            .bridge_request(reqwest::Method::POST, path, Some(payload), timeout)
            .await
        {
            Ok(data) => SendResult::ok(
                data.get("messageId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err((error, kind)) => SendResult::failed(error, kind),
        }
    }

    async fn send_read_receipt(&self, data: &Value) {
        if !self.inner.config.send_read_receipts {
            return;
        }
        let Some(key) = data.get("readReceiptKey").filter(|value| value.is_object()) else {
            return;
        };
        let _ = self
            .bridge_request(
                reqwest::Method::POST,
                "/read",
                Some(json!({"key": key})),
                Duration::from_secs(5),
            )
            .await;
    }

    /// Poll the bridge once, dispatching normalized messages and sending read receipts.
    pub async fn poll_once(&self) -> usize {
        let messages = match self
            .bridge_request(
                reqwest::Method::GET,
                "/messages",
                None,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(Value::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(_) => return 0,
        };
        let mut dispatched = 0usize;
        for data in messages {
            if data.get("event").and_then(Value::as_str) == Some("delivery_status") {
                continue;
            }
            if let Some(event) = self.build_message_event(&data).await {
                let sender = self
                    .inner
                    .inbound
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(sender) = sender {
                    let _ = sender.send(event).await;
                    dispatched += 1;
                }
                self.send_read_receipt(&data).await;
            }
        }
        dispatched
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
            let interval = Duration::from_millis(inner.config.poll_interval_ms.max(1));
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(interval) => {
                        let platform = WhatsAppBridgePlatform { inner: inner.clone() };
                        let _ = platform.poll_once().await;
                    }
                }
            }
        });
    }
}

#[async_trait]
impl Platform for WhatsAppBridgePlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("whatsapp")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: false,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if self.token().is_empty() {
            let token = match load_or_create_bridge_token(&self.inner.config.session_path, false) {
                Ok(token) => token,
                Err(error) => {
                    return Ok(self.set_fatal(
                        "whatsapp_bridge_token_failed",
                        format!("could not load or create the WhatsApp bridge token: {error}"),
                        false,
                    ));
                }
            };
            *self
                .inner
                .token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
        }
        let token = self.token();
        if token.is_empty() {
            return Ok(self.set_fatal(
                "whatsapp_bridge_token_missing",
                "WhatsApp bridge token is missing",
                false,
            ));
        }
        match self.authenticated_health_with_token(&token).await {
            Ok(Some(_health)) => {}
            Ok(None) => {
                return Ok(self.set_fatal(
                    "whatsapp_bridge_auth_failed",
                    "WhatsApp bridge failed authentication proof or /health",
                    true,
                ));
            }
            Err(error) => {
                return Ok(self.set_fatal(
                    "whatsapp_bridge_unavailable",
                    format!(
                        "cannot reach WhatsApp bridge at {}: {error}",
                        self.inner.config.base_url()
                    ),
                    true,
                ));
            }
        }
        self.inner.connected.store(true, Ordering::SeqCst);
        self.spawn_poll_loop();
        Ok(true)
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
        let _ = Self::is_interim_send(content, metadata);
        if content.trim().is_empty() {
            return SendResult::ok(None);
        }
        let jid = to_whatsapp_jid(chat_id);
        let formatted = format_message(content);
        let limit = self.outgoing_chunk_limit();
        let chunks = crate::platform::split_message(&formatted, limit);
        let mut ids = Vec::new();
        let mut last_id = None;
        for (index, chunk) in chunks.iter().enumerate() {
            let mut payload = json!({"chatId": jid, "message": chunk});
            if index == 0
                && let Some(reply_to) = reply_to.filter(|id| !id.is_empty())
            {
                payload["replyTo"] = json!(reply_to);
            }
            if index == 0
                && let Some(mentions) = metadata
                    .and_then(|metadata| metadata.get("mentions"))
                    .and_then(Value::as_array)
                    .filter(|mentions| !mentions.is_empty())
            {
                payload["mentions"] = Value::Array(mentions.clone());
            }
            let result = self
                .post_bridge_message("/send", payload, Duration::from_secs(30))
                .await;
            if !result.success {
                let mut failed = result;
                failed.mark_partial_delivery(index, chunks.len());
                return failed;
            }
            last_id = result.message_id.clone();
            if let Some(id) = result.message_id {
                ids.push(id);
            }
        }
        let continuation = ids
            .iter()
            .take(ids.len().saturating_sub(1))
            .cloned()
            .collect();
        let mut result = SendResult::ok(last_id);
        result.continuation_message_ids = continuation;
        result
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        let payload = json!({
            "chatId": to_whatsapp_jid(chat_id),
            "messageId": message_id,
            "message": content,
        });
        match self
            .bridge_request(
                reqwest::Method::POST,
                "/edit",
                Some(payload),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err((error, kind)) => SendResult::failed(error, kind),
        }
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_in(chat_id, media, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let path = &media.location;
        if !Path::new(path).is_file() {
            return SendResult::failed(format!("File not found: {path}"), SendErrorKind::NotFound);
        }
        if let Some(policy) = &self.inner.media_policy
            && policy
                .validate(path, crate::platform_support::now_seconds())
                .is_none()
        {
            return SendResult::failed(
                "WhatsApp media path rejected by the media policy",
                SendErrorKind::Forbidden,
            );
        }
        let media_type = match media.kind {
            MessageType::Photo => "image",
            MessageType::Video => "video",
            MessageType::Voice | MessageType::Audio => "audio",
            _ => bridge_media_type(path, false, true),
        };
        let mut payload = json!({
            "chatId": to_whatsapp_jid(chat_id),
            "filePath": path,
            "mediaType": media_type,
        });
        if let Some(caption) = caption.filter(|text| !text.is_empty()) {
            payload["caption"] = json!(caption);
        }
        if let Some(name) = &media.file_name {
            payload["fileName"] = json!(name);
        }
        if let Some(reply_to) = reply_to.filter(|value| !value.is_empty()) {
            payload["replyTo"] = json!(reply_to);
        }
        if let Some(mentions) = metadata
            .and_then(|metadata| metadata.get("mentions"))
            .and_then(Value::as_array)
            .filter(|mentions| !mentions.is_empty())
        {
            payload["mentions"] = Value::Array(mentions.clone());
        }
        let result = self
            .post_bridge_message("/send-media", payload, Duration::from_secs(120))
            .await;
        if result.success
            && let Some(id) = &result.message_id
        {
            let mut cache = self
                .inner
                .sent_media
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.push_back((to_whatsapp_jid(chat_id), id.clone()));
            while cache.len() > 200 {
                cache.pop_front();
            }
        }
        result
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let _ = self
            .post_bridge_message(
                "/typing",
                json!({"chatId": to_whatsapp_jid(chat_id)}),
                Duration::from_secs(5),
            )
            .await;
        Ok(())
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        multi_select: bool,
        _clarify_id: &str,
        _session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let clean: Vec<String> = choices
            .iter()
            .map(|choice| choice.trim().to_owned())
            .filter(|choice| !choice.is_empty())
            .collect();
        if !multi_select && (2..=12).contains(&clean.len()) {
            let result = self
                .post_bridge_message(
                    "/send-poll",
                    json!({
                        "chatId": to_whatsapp_jid(chat_id),
                        "question": question.trim(),
                        "options": clean,
                        "selectableCount": 1,
                    }),
                    Duration::from_secs(30),
                )
                .await;
            if result.success {
                return result;
            }
        }
        let text = format_clarify_prompt(question, choices, multi_select);
        self.send(chat_id, &text, None, metadata).await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        if let Ok(data) = self
            .bridge_request(
                reqwest::Method::GET,
                &format!("chat/{}", to_whatsapp_jid(chat_id)),
                None,
                Duration::from_secs(10),
            )
            .await
        {
            return json!({
                "name": data.get("name").and_then(Value::as_str).unwrap_or(chat_id),
                "type": if data.get("isGroup").and_then(Value::as_bool) == Some(true) { "group" } else { "dm" },
                "participants": data.get("participants").cloned().unwrap_or_else(|| json!([])),
            });
        }
        json!({"name": chat_id, "type": "dm"})
    }
}

impl WhatsAppBridgePlatform {
    async fn authenticated_health_with_token(
        &self,
        token: &str,
    ) -> std::result::Result<Option<Value>, String> {
        let challenge = uuid::Uuid::new_v4().simple().to_string();
        let response = self
            .inner
            .client
            .get(self.url("/auth-proof"))
            .header("X-Hermes-Bridge-Challenge", &challenge)
            .timeout(Duration::from_millis(
                self.inner.config.bridge_health_timeout_ms,
            ))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if response.status() != StatusCode::OK {
            return Ok(None);
        }
        let proof_body: Value = response.json().await.unwrap_or(Value::Null);
        let proof = proof_body
            .get("authProof")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expected = bridge_auth_proof(token, &challenge);
        if !constant_time_eq(proof.as_bytes(), expected.as_bytes()) {
            return Ok(None);
        }
        let response = self
            .inner
            .client
            .get(self.url("/health"))
            .bearer_auth(token)
            .timeout(Duration::from_millis(
                self.inner.config.bridge_health_timeout_ms,
            ))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if response.status() != StatusCode::OK {
            return Ok(None);
        }
        Ok(Some(response.json().await.unwrap_or(Value::Null)))
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "whatsapp",
        "WhatsApp",
        PlatformSource::Builtin,
        &["WHATSAPP_ENABLED"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = WhatsAppBridgeConfig::from_extra(&config.extra, &env);
            match WhatsAppBridgePlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[whatsapp] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_whatsapp_jid)
}

#[cfg(test)]
mod tests;
