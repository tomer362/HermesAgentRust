//! Signal adapter via a `signal-cli` HTTP/JSON-RPC daemon, ported from upstream
//! `plugins/platforms/signal/adapter.py` and `signal_format.py`.
//!
//! Inbound envelopes are received by polling the daemon's JSON-RPC `receive` method (the upstream
//! SSE listener is represented by bounded polling here), normalized (groups, mention gating,
//! quotes, attachments fetched through `getAttachment` and cached in the profile media cache), and
//! handed to the router. Outbound text is converted to Signal plain text + `textStyle`/`textStyles`
//! ranges, UTF-16 chunked at 8000 units, and sent over JSON-RPC `send` with attachments, quotes,
//! reactions and typing. Remaining gaps are recorded in `docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

mod rate_limit;
mod sse;
pub use rate_limit::{
    AttachmentScheduler, BUCKET_CAPACITY, DEFAULT_RETRY_AFTER_SECONDS, MAX_ATTACHMENTS_PER_MSG,
    MAX_ATTEMPTS, PACING_NOTICE_THRESHOLD_SECONDS,
};
pub use sse::{
    HEALTH_CHECK_INTERVAL_MS, HEALTH_CHECK_STALE_THRESHOLD_MS, SSE_RETRY_DELAY_INITIAL_MS,
    SSE_RETRY_DELAY_MAX_MS, SseBuffer, SseHealth, SseLine,
};

type AuthzEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub const MAX_MESSAGE_LENGTH: usize = 8000;
pub const DEFAULT_SIGNAL_HTTP_URL: &str = "http://127.0.0.1:8080";
const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
const RECENT_SENT_LIMIT: usize = 512;
const SENT_MESSAGE_LIMIT: usize = 500;
const SEEN_LIMIT: usize = 2000;
const RECENT_SENT_TTL: Duration = Duration::from_secs(300);

/// Authorization env names declared by upstream `signal/gateway_env.py`.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("SIGNAL_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("SIGNAL_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct SignalConfig {
    pub http_url: String,
    pub account: String,
    pub ignore_stories: bool,
    pub require_mention: bool,
    pub group_allow_from: HashSet<String>,
    pub max_attachment_bytes: u64,
    pub poll_interval_ms: u64,
    pub reactions: bool,
    pub max_message_length: usize,
    /// Inbound transport: `polling` (default, JSON-RPC `receive`) or `sse` (`/api/v1/events`).
    pub receive_mode: String,
    pub health_check_interval_ms: u64,
    pub health_stale_ms: u64,
    pub sse_retry_initial_ms: u64,
    pub sse_retry_max_ms: u64,
}

impl Default for SignalConfig {
    fn default() -> Self {
        Self {
            http_url: DEFAULT_SIGNAL_HTTP_URL.to_owned(),
            account: String::new(),
            ignore_stories: true,
            require_mention: false,
            group_allow_from: HashSet::new(),
            max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            reactions: true,
            max_message_length: MAX_MESSAGE_LENGTH,
            receive_mode: "polling".to_owned(),
            health_check_interval_ms: HEALTH_CHECK_INTERVAL_MS,
            health_stale_ms: HEALTH_CHECK_STALE_THRESHOLD_MS,
            sse_retry_initial_ms: SSE_RETRY_DELAY_INITIAL_MS,
            sse_retry_max_ms: SSE_RETRY_DELAY_MAX_MS,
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

fn extra_csv(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> HashSet<String> {
    let raw = extra.get(key).map_or_else(
        || env(env_name).unwrap_or_default(),
        |value| match value {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(","),
            _ => String::new(),
        },
    );
    crate::authz::allow_set(&raw).into_iter().collect()
}

impl SignalConfig {
    pub fn new(http_url: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            http_url: http_url.into().trim().trim_end_matches('/').to_owned(),
            account: account.into().trim().to_owned(),
            ..Self::default()
        }
    }

    /// Parse `platforms.signal` extra with `SIGNAL_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let http_url = extra_text(extra, "http_url", "SIGNAL_HTTP_URL", env).unwrap_or_default();
        let poll_interval_ms =
            extra_text(extra, "poll_interval_ms", "SIGNAL_POLL_INTERVAL_MS", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.poll_interval_ms)
                .max(1);
        let max_message_length = extra_text(
            extra,
            "max_message_length",
            "SIGNAL_MAX_MESSAGE_LENGTH",
            env,
        )
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(defaults.max_message_length, |value| {
            value.clamp(500, MAX_MESSAGE_LENGTH)
        });
        let receive_mode = extra_text(extra, "receive_mode", "SIGNAL_RECEIVE_MODE", env)
            .map(|mode| mode.trim().to_ascii_lowercase())
            .filter(|mode| matches!(mode.as_str(), "polling" | "sse"))
            .unwrap_or_else(|| defaults.receive_mode.clone());
        let numeric = |key: &str, env_name: &str, default: u64| {
            extra_text(extra, key, env_name, env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(default)
                .max(1)
        };
        let health_check_interval_ms = numeric(
            "health_check_interval_ms",
            "SIGNAL_HEALTH_CHECK_INTERVAL_MS",
            defaults.health_check_interval_ms,
        );
        let health_stale_ms = numeric(
            "health_stale_ms",
            "SIGNAL_HEALTH_STALE_MS",
            defaults.health_stale_ms,
        );
        let sse_retry_initial_ms = numeric(
            "sse_retry_initial_ms",
            "SIGNAL_SSE_RETRY_INITIAL_MS",
            defaults.sse_retry_initial_ms,
        );
        let sse_retry_max_ms = numeric(
            "sse_retry_max_ms",
            "SIGNAL_SSE_RETRY_MAX_MS",
            defaults.sse_retry_max_ms,
        )
        .max(sse_retry_initial_ms);
        Self {
            http_url: http_url.trim_end_matches('/').to_owned(),
            account: extra_text(extra, "account", "SIGNAL_ACCOUNT", env).unwrap_or_default(),
            ignore_stories: extra_bool(
                extra,
                "ignore_stories",
                "SIGNAL_IGNORE_STORIES",
                defaults.ignore_stories,
                env,
            ),
            require_mention: extra_bool(
                extra,
                "require_mention",
                "SIGNAL_REQUIRE_MENTION",
                defaults.require_mention,
                env,
            ),
            group_allow_from: extra_csv(
                extra,
                "group_allowed_users",
                "SIGNAL_GROUP_ALLOWED_USERS",
                env,
            ),
            max_attachment_bytes: extra_text(
                extra,
                "max_attachment_bytes",
                "SIGNAL_MAX_ATTACHMENT_BYTES",
                env,
            )
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(defaults.max_attachment_bytes)
            .max(1),
            poll_interval_ms,
            reactions: extra_bool(
                extra,
                "reactions",
                "SIGNAL_REACTIONS",
                defaults.reactions,
                env,
            ),
            max_message_length,
            receive_mode,
            health_check_interval_ms,
            health_stale_ms,
            sse_retry_initial_ms,
            sse_retry_max_ms,
        }
    }

    pub fn configured(&self) -> bool {
        !self.http_url.trim().is_empty() && !self.account.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
struct SignalError {
    status: u16,
    code: Option<i64>,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for SignalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            write!(formatter, "Signal RPC request failed: {}", self.message)
        } else {
            write!(
                formatter,
                "Signal RPC failed (HTTP {}): {}",
                self.status, self.message
            )
        }
    }
}

impl std::error::Error for SignalError {}

impl SignalError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: None,
            message: message.into(),
            retry_after: None,
        }
    }

    fn is_rate_limit(&self) -> bool {
        if self.status == 429 || self.code == Some(-5) {
            return true;
        }
        let lower = self.message.to_ascii_lowercase();
        lower.contains("[429]")
            || lower.contains("ratelimit")
            || lower.contains("ratelimit_error")
            || lower.contains("retrylaterexception")
            || lower.contains("retry after")
    }

    fn kind(&self) -> SendErrorKind {
        if self.is_rate_limit() {
            return SendErrorKind::RateLimited;
        }
        match self.status {
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            400 | 413 | 422 => SendErrorKind::BadFormat,
            0 => SendErrorKind::Transient,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }
}

static RETRY_AFTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)retry after\s+(\d+(?:\.\d+)?)\s*second").unwrap());

fn extract_retry_after(error: &Value) -> Option<f64> {
    let mut best: Option<f64> = None;
    if let Some(results) = error
        .pointer("/data/response/results")
        .and_then(Value::as_array)
    {
        for result in results {
            if let Some(seconds) = result.get("retryAfterSeconds").and_then(Value::as_f64)
                && seconds > 0.0
            {
                best = Some(best.map_or(seconds, |current| current.max(seconds)));
            }
        }
    }
    if best.is_some() {
        return best;
    }
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    RETRY_AFTER_RE
        .captures(message)
        .and_then(|capture| capture.get(1))
        .and_then(|value| value.as_str().parse::<f64>().ok())
}

fn error_from_json(error: &Value, status: u16) -> SignalError {
    let code = error.get("code").and_then(Value::as_i64);
    let message = match error {
        Value::String(text) => text.clone(),
        _ => error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string()),
    };
    SignalError {
        status,
        code,
        message,
        retry_after: extract_retry_after(error),
    }
}

fn base64_decode(raw: &str) -> Option<Vec<u8>> {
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

fn mime_for_extension(name: &str) -> &'static str {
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
        Some("aac") => "audio/aac",
        Some("pdf") => "application/pdf",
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
        MessageType::Voice
    } else {
        MessageType::Document
    }
}

fn render_mentions(text: &str, mentions: &[Value]) -> String {
    if mentions.is_empty() || !text.contains('\u{FFFC}') {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    let mut ordered: Vec<(usize, usize, String)> = mentions
        .iter()
        .filter_map(|mention| {
            let start = mention.get("start").and_then(Value::as_u64)? as usize;
            let length = mention.get("length").and_then(Value::as_u64).unwrap_or(1) as usize;
            let identifier = mention
                .get("number")
                .and_then(Value::as_str)
                .or_else(|| mention.get("uuid").and_then(Value::as_str))
                .unwrap_or("user");
            Some((start, length.max(1), format!("@{identifier}")))
        })
        .collect();
    ordered.sort_by_key(|item| std::cmp::Reverse(item.0));
    for (start, length, replacement) in ordered {
        if start >= chars.len() {
            continue;
        }
        let end = (start + length).min(chars.len());
        let replacement: Vec<char> = replacement.chars().collect();
        chars.splice(start..end, replacement);
    }
    chars.into_iter().collect()
}

fn quote_author(quote: &Value) -> Option<String> {
    const KEYS: [&str; 6] = [
        "author",
        "authorNumber",
        "authorUuid",
        "authorAci",
        "authorServiceId",
        "authorServiceIdString",
    ];
    KEYS.iter().find_map(|key| {
        quote.get(*key).and_then(|value| match value {
            Value::String(text) if !text.is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    })
}

// ---------------------------------------------------------------------------
// Signal markdown formatting (upstream `signal_format.py`)
// ---------------------------------------------------------------------------

fn normalize_bullets_and_blocks(input: &str) -> (String, Vec<(usize, usize, &'static str)>) {
    let mut out = String::new();
    let mut styles: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut first = true;
    let mut fence_run: Option<usize> = None;
    let mut code_start: Option<usize> = None;
    let mut code_lines = 0usize;

    for line in input.split('\n') {
        let trimmed = line.trim();
        if fence_run.is_none() && trimmed.starts_with("```") {
            fence_run = Some(trimmed.chars().take_while(|ch| *ch == '`').count());
            code_start = None;
            code_lines = 0;
            continue;
        }
        if let Some(run) = fence_run {
            let closing = trimmed.chars().take_while(|ch| *ch == '`').count();
            if closing >= run && trimmed.chars().skip(closing).all(|ch| ch.is_whitespace()) {
                if let Some(start) = code_start
                    && out.len() > start
                {
                    styles.push((start, out.len(), "MONOSPACE"));
                }
                fence_run = None;
                code_start = None;
                code_lines = 0;
                continue;
            }
            if code_lines == 0 {
                if !first {
                    out.push('\n');
                }
                first = false;
                code_start = Some(out.len());
            } else {
                out.push('\n');
            }
            out.push_str(line);
            code_lines += 1;
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        // Heading: strip `# ` markers and bold the heading text.
        let heading_prefix = line.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&heading_prefix)
            && line
                .chars()
                .nth(heading_prefix)
                .is_some_and(|ch| ch == ' ' || ch == '\t')
        {
            let hash_bytes = line
                .char_indices()
                .nth(heading_prefix)
                .map_or(line.len(), |(index, _)| index);
            let after_hashes = &line[hash_bytes..];
            let whitespace_bytes = after_hashes.len() - after_hashes.trim_start().len();
            let rest = &after_hashes[whitespace_bytes..];
            let start = out.len();
            out.push_str(rest);
            if out.len() > start {
                styles.push((start, out.len(), "BOLD"));
            }
            continue;
        }
        // Bullet markers become the Unicode bullet Signal renders.
        let indent = line
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .count();
        let after_indent = &line[line
            .char_indices()
            .nth(indent)
            .map_or(line.len(), |(index, _)| index)..];
        let mut replaced = false;
        if indent <= 3 {
            for marker in ['-', '*', '+'] {
                if let Some(rest) = after_indent.strip_prefix(marker)
                    && rest.starts_with([' ', '\t'])
                {
                    out.push_str(
                        &line[..line
                            .char_indices()
                            .nth(indent)
                            .map_or(line.len(), |(index, _)| index)],
                    );
                    out.push_str("• ");
                    out.push_str(rest.trim_start_matches([' ', '\t']));
                    replaced = true;
                    break;
                }
            }
        }
        if !replaced {
            out.push_str(line);
        }
    }
    (out, styles)
}

static NEWLINES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
static CODE_INLINE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`\n]+?)`").unwrap());
static BOLD_STAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\*\*(.+?)\*\*").unwrap());
static BOLD_UNDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)__(.+?)__").unwrap());
static STRIKE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)~~(.+?)~~").unwrap());
static ITALIC_STAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*([^*\n]+?)\*").unwrap());
static ITALIC_UNDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_([^_\n]+?)_").unwrap());

#[derive(Debug, Clone)]
struct InlineMatch {
    start: usize,
    end: usize,
    group_start: usize,
    group_end: usize,
    style: &'static str,
}

fn char_before(text: &str, index: usize) -> Option<char> {
    text[..index].chars().next_back()
}

fn char_after(text: &str, index: usize) -> Option<char> {
    text[index..].chars().next()
}

fn collect_inline_matches(
    text: &str,
    region_start: usize,
    region_end: usize,
    occupied: &mut Vec<(usize, usize)>,
    matches: &mut Vec<InlineMatch>,
) {
    let patterns: [(&Regex, &'static str, bool); 6] = [
        (&CODE_INLINE_RE, "MONOSPACE", false),
        (&BOLD_STAR_RE, "BOLD", false),
        (&BOLD_UNDER_RE, "BOLD", false),
        (&STRIKE_RE, "STRIKETHROUGH", false),
        (&ITALIC_STAR_RE, "ITALIC", true),
        (&ITALIC_UNDER_RE, "ITALIC", true),
    ];
    let region = &text[region_start..region_end];
    for (pattern, style, italic) in patterns {
        let mut cursor = 0usize;
        while cursor < region.len() {
            let Some(found) = pattern.captures_at(region, cursor) else {
                break;
            };
            let whole = found.get(0).unwrap();
            let group = found.get(1).unwrap();
            let start = region_start + whole.start();
            let end = region_start + whole.end();
            let group_start = region_start + group.start();
            let group_end = region_start + group.end();
            let mut accepted = group_start < group_end
                && !occupied
                    .iter()
                    .any(|(used_start, used_end)| start < *used_end && end > *used_start);
            if accepted && italic && style == "ITALIC" {
                let marker = text[start..].chars().next().unwrap_or('*');
                if char_before(text, start).is_some_and(|ch| ch == marker) {
                    accepted = false;
                }
                if char_after(text, start + marker.len_utf8())
                    .is_some_and(|ch| ch == marker || ch.is_whitespace())
                {
                    accepted = false;
                }
                if char_after(text, end).is_some_and(|ch| ch == marker) {
                    accepted = false;
                }
                if marker == '_'
                    && (char_before(text, start)
                        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
                        || char_after(text, end)
                            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_'))
                {
                    accepted = false;
                }
            }
            if accepted {
                occupied.push((start, end));
                matches.push(InlineMatch {
                    start,
                    end,
                    group_start,
                    group_end,
                    style,
                });
                cursor = whole.end();
            } else {
                // Do not let a rejected overlapping match consume the opening marker of a
                // later real match (e.g. the last `*` of `**bold**` pairing with `*italic*`).
                cursor = whole.start() + 1;
            }
        }
    }
}

fn adjust_position(position: usize, removals: &[(usize, usize)]) -> usize {
    let mut shift = 0usize;
    for (remove_pos, remove_len) in removals {
        if *remove_pos >= position {
            break;
        }
        shift += (*remove_len).min(position - *remove_pos);
    }
    position - shift
}

/// Convert Markdown into Signal plain text plus UTF-16 `start:length:STYLE` ranges.
pub fn markdown_to_signal(raw: &str) -> (String, Vec<String>) {
    let text = NEWLINES_RE.replace_all(raw.trim(), "\n\n").into_owned();
    let (intermediate, mut raw_styles) = normalize_bullets_and_blocks(&text);
    let code_spans: Vec<(usize, usize)> = raw_styles
        .iter()
        .filter(|(_, _, style)| *style == "MONOSPACE")
        .map(|(start, end, _)| (*start, *end))
        .collect();
    let mut prose_regions = Vec::new();
    let mut cursor = 0usize;
    for (start, end) in &code_spans {
        if *start > cursor {
            prose_regions.push((cursor, *start));
        }
        cursor = (*end).max(cursor);
    }
    if cursor < intermediate.len() {
        prose_regions.push((cursor, intermediate.len()));
    }
    let mut occupied = Vec::new();
    let mut inline_matches = Vec::new();
    for (start, end) in prose_regions {
        collect_inline_matches(
            &intermediate,
            start,
            end,
            &mut occupied,
            &mut inline_matches,
        );
    }
    inline_matches.sort_by_key(|found| found.start);
    let mut removals: Vec<(usize, usize)> = Vec::new();
    for found in &inline_matches {
        if found.group_start > found.start {
            removals.push((found.start, found.group_start - found.start));
        }
        if found.end > found.group_end {
            removals.push((found.group_end, found.end - found.group_end));
        }
        raw_styles.push((found.group_start, found.group_end, found.style));
    }
    removals.sort();
    let mut result = String::with_capacity(intermediate.len());
    let mut cursor = 0usize;
    for (remove_pos, remove_len) in &removals {
        if *remove_pos < cursor {
            continue;
        }
        result.push_str(&intermediate[cursor..*remove_pos]);
        cursor = *remove_pos + *remove_len;
    }
    result.push_str(&intermediate[cursor.min(intermediate.len())..]);

    let mut positioned: Vec<(usize, usize, &'static str)> = Vec::new();
    for (start, end, style) in raw_styles {
        let adjusted_start = adjust_position(start, &removals);
        let adjusted_end = adjust_position(end, &removals);
        if adjusted_start < adjusted_end && adjusted_end <= result.len() {
            positioned.push((adjusted_start, adjusted_end, style));
        }
    }
    positioned.sort_by_key(|(start, end, _)| (*start, *end));
    let mut styles = Vec::new();
    for (start, end, style) in positioned {
        if !result.is_char_boundary(start) || !result.is_char_boundary(end) {
            continue;
        }
        let utf16_start = result[..start].encode_utf16().count();
        let utf16_len = result[start..end].encode_utf16().count();
        if utf16_len > 0 {
            styles.push(format!("{utf16_start}:{utf16_len}:{style}"));
        }
    }
    (result, styles)
}

/// Split converted Signal text into UTF-16-limited chunks, translating style ranges per chunk.
pub fn split_signal_chunks(
    plain: &str,
    styles: &[String],
    max_length: usize,
) -> Vec<(String, Vec<String>)> {
    let total_utf16 = plain.encode_utf16().count();
    if total_utf16 <= max_length {
        return vec![(plain.to_owned(), styles.to_vec())];
    }
    let body_limit = max_length.saturating_sub(10).max(1);
    let chars: Vec<char> = plain.chars().collect();
    let mut offsets: Vec<usize> = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0usize;
    offsets.push(0);
    for ch in &chars {
        offset += ch.len_utf16();
        offsets.push(offset);
    }
    let mut chunks: Vec<(String, Vec<String>)> = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = start + 1;
        while end < chars.len() && offsets[end + 1] <= offsets[start] + body_limit {
            end += 1;
        }
        let chunk_start_u16 = offsets[start];
        let chunk_end_u16 = offsets[end];
        let mut chunk_styles = Vec::new();
        for style in styles {
            let parts: Vec<&str> = style.splitn(3, ':').collect();
            if parts.len() != 3 {
                continue;
            }
            let (Ok(style_start), Ok(style_len)) =
                (parts[0].parse::<usize>(), parts[1].parse::<usize>())
            else {
                continue;
            };
            let style_end = style_start + style_len;
            let overlap_start = style_start.max(chunk_start_u16);
            let overlap_end = style_end.min(chunk_end_u16);
            if overlap_start < overlap_end {
                chunk_styles.push(format!(
                    "{}:{}:{}",
                    overlap_start - chunk_start_u16,
                    overlap_end - overlap_start,
                    parts[2]
                ));
            }
        }
        chunks.push((chars[start..end].iter().collect(), chunk_styles));
        start = end;
    }
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, (text, styles))| (format!("{text} ({}/{total})", index + 1), styles))
        .collect()
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

struct SeenKeys {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenKeys {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, key: &str) -> bool {
        if key.is_empty() {
            return true;
        }
        if self.set.contains(key) {
            return false;
        }
        if self.order.len() >= SEEN_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(key.to_owned());
        self.set.insert(key.to_owned());
        true
    }
}

pub struct SignalPlatform {
    client: reqwest::Client,
    config: SignalConfig,
    platform_config: PlatformConfig,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    authz_env: Option<AuthzEnv>,
    seen: Mutex<SeenKeys>,
    sent_timestamps: Mutex<VecDeque<(i64, Instant)>>,
    sent_message_timestamps: Mutex<VecDeque<String>>,
    recipient_uuid: Mutex<HashMap<String, String>>,
    inbound_targets: Mutex<HashMap<(String, String), (String, i64)>>,
    pending_reactions: Mutex<HashMap<(String, String), bool>>,
    attachment_scheduler: Mutex<AttachmentScheduler>,
    rpc_counter: AtomicU64,
    stop: Mutex<Option<CancellationToken>>,
}

impl SignalPlatform {
    fn configured_proxy(&self) -> Option<String> {
        self.platform_config
            .extra
            .get("proxy_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    pub fn new(config: SignalConfig) -> Result<Self> {
        if config.http_url.trim().is_empty() {
            bail!("Signal requires a signal-cli HTTP URL");
        }
        if config.account.trim().is_empty() {
            bail!("Signal requires an account (E.164 phone number)");
        }
        let client = crate::proxy::client_builder("SIGNAL_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Signal HTTP client")?;
        Ok(Self {
            client,
            config,
            platform_config: PlatformConfig {
                enabled: true,
                enabled_explicit: true,
                extra: BTreeMap::new(),
            },
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            authz_env: None,
            seen: Mutex::new(SeenKeys::new()),
            sent_timestamps: Mutex::default(),
            sent_message_timestamps: Mutex::default(),
            recipient_uuid: Mutex::default(),
            inbound_targets: Mutex::default(),
            pending_reactions: Mutex::default(),
            attachment_scheduler: Mutex::new(AttachmentScheduler::default()),
            rpc_counter: AtomicU64::new(1),
            stop: Mutex::default(),
        })
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        if let Some(configured) = extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("SIGNAL_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.client = client;
        }
        self.platform_config.extra = extra.clone();
        self
    }

    #[must_use]
    pub fn with_env(mut self, env: AuthzEnv) -> Self {
        self.authz_env = Some(env);
        self
    }

    pub fn config(&self) -> &SignalConfig {
        &self.config
    }

    fn env_value(&self, name: &str) -> Option<String> {
        match &self.authz_env {
            Some(env) => env(name),
            None => hermes_config::credentials::get(name),
        }
    }

    fn api(&self) -> &str {
        self.config.http_url.trim_end_matches('/')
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

    fn next_rpc_id(&self, method: &str) -> String {
        let counter = self.rpc_counter.fetch_add(1, Ordering::Relaxed);
        format!("{method}_{counter}")
    }

    async fn rpc(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, SignalError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": self.next_rpc_id(method),
        });
        let response = self
            .client
            .post(format!("{}/api/v1/rpc", self.api()))
            .json(&payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| SignalError::transport(error.to_string()))?;
        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 429 {
            let mut error = payload
                .get("error")
                .map(|error| error_from_json(error, status))
                .unwrap_or_else(|| SignalError {
                    status,
                    code: None,
                    message: text.chars().take(300).collect(),
                    retry_after: None,
                });
            error.retry_after = error.retry_after.or(retry_header);
            return Err(error);
        }
        if !(200..300).contains(&status) {
            let mut error = payload
                .get("error")
                .map(|error| error_from_json(error, status))
                .unwrap_or_else(|| SignalError {
                    status,
                    code: None,
                    message: text.chars().take(300).collect(),
                    retry_after: None,
                });
            error.retry_after = error.retry_after.or(retry_header);
            return Err(error);
        }
        if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
            return Err(error_from_json(error, status));
        }
        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
    }

    fn validate_send_result(result: &Value) -> Result<Option<i64>, String> {
        let mut timestamp = result.get("timestamp").and_then(|value| match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse::<i64>().ok(),
            _ => None,
        });
        if let Some(results) = result.get("results").and_then(Value::as_array) {
            for item in results {
                if let Some(kind) = item.get("type").and_then(Value::as_str)
                    && kind != "SUCCESS"
                {
                    let mut message = kind.to_owned();
                    if let Some(extra) = item.get("retryAfterSeconds") {
                        message.push_str(&format!(" retryAfterSeconds={extra}"));
                    }
                    return Err(message);
                }
                if item.get("success").and_then(Value::as_bool) == Some(false) {
                    let message = item
                        .get("failure")
                        .and_then(Value::as_str)
                        .unwrap_or("Recipient delivery failed");
                    return Err(message.to_owned());
                }
                if timestamp.is_none() {
                    timestamp = item.get("timestamp").and_then(Value::as_i64);
                }
            }
        }
        Ok(timestamp)
    }

    fn track_sent_timestamp(&self, timestamp: Option<i64>) {
        let Some(timestamp) = timestamp else {
            return;
        };
        if let Ok(mut queue) = self.sent_timestamps.lock() {
            let now = Instant::now();
            queue.push_back((timestamp, now));
            while queue
                .front()
                .is_some_and(|(_, at)| now.duration_since(*at) > RECENT_SENT_TTL)
            {
                queue.pop_front();
            }
            while queue.len() > RECENT_SENT_LIMIT {
                queue.pop_front();
            }
        }
        if let Ok(mut queue) = self.sent_message_timestamps.lock() {
            let key = timestamp.to_string();
            if let Some(index) = queue.iter().position(|item| item == &key) {
                queue.remove(index);
            }
            queue.push_back(key);
            while queue.len() > SENT_MESSAGE_LIMIT {
                queue.pop_front();
            }
        }
    }

    fn consume_sent_timestamp(&self, timestamp: i64) -> bool {
        let Ok(mut queue) = self.sent_timestamps.lock() else {
            return false;
        };
        if let Some(index) = queue.iter().position(|(value, _)| *value == timestamp) {
            queue.remove(index);
            return true;
        }
        false
    }

    fn remember_quote_timestamp(&self, timestamp: i64) -> bool {
        self.sent_message_timestamps
            .lock()
            .map(|queue| queue.iter().any(|value| value == &timestamp.to_string()))
            .unwrap_or(false)
    }

    fn remember_recipient(&self, number: Option<&str>, service_id: Option<&str>) {
        let (Some(number), Some(service_id)) = (number, service_id) else {
            return;
        };
        if number.is_empty() || service_id.is_empty() {
            return;
        }
        if let Ok(mut map) = self.recipient_uuid.lock() {
            map.insert(number.to_owned(), service_id.to_owned());
        }
    }

    fn group_allowed(&self, group_id: &str) -> bool {
        if self.config.group_allow_from.is_empty() {
            return false;
        }
        self.config.group_allow_from.contains("*")
            || self.config.group_allow_from.contains(group_id)
    }

    async fn resolve_recipient(&self, chat_id: &str) -> String {
        if chat_id.starts_with("group:")
            || !(chat_id.starts_with('+')
                && chat_id[1..].chars().all(|ch| ch.is_ascii_digit())
                && (7..=15).contains(&(chat_id.len() - 1)))
        {
            return chat_id.to_owned();
        }
        if let Ok(map) = self.recipient_uuid.lock()
            && let Some(found) = map.get(chat_id)
        {
            return found.clone();
        }
        if let Ok(contacts) = self
            .rpc(
                "listContacts",
                json!({"account": self.config.account, "allRecipients": true}),
                Duration::from_secs(30),
            )
            .await
        {
            for contact in contacts.as_array().into_iter().flatten() {
                let number = contact.get("number").and_then(Value::as_str);
                let service_id = contact
                    .get("uuid")
                    .and_then(Value::as_str)
                    .or_else(|| contact.get("serviceId").and_then(Value::as_str))
                    .or_else(|| {
                        contact
                            .pointer("/profile/serviceId")
                            .and_then(Value::as_str)
                    });
                if let (Some(number), Some(service_id)) = (number, service_id) {
                    self.remember_recipient(Some(number), Some(service_id));
                }
            }
        }
        self.recipient_uuid
            .lock()
            .ok()
            .and_then(|map| map.get(chat_id).cloned())
            .unwrap_or_else(|| chat_id.to_owned())
    }

    async fn target_params(
        &self,
        params: &mut serde_json::Map<String, Value>,
        chat_id: &str,
        resolve: bool,
    ) {
        if let Some(group_id) = chat_id.strip_prefix("group:") {
            params.insert("groupId".to_owned(), json!(group_id));
        } else {
            let recipient = if resolve {
                self.resolve_recipient(chat_id).await
            } else {
                chat_id.to_owned()
            };
            params.insert("recipient".to_owned(), json!([recipient]));
        }
    }

    async fn send_rpc(
        &self,
        params: serde_json::Map<String, Value>,
        timeout: Duration,
    ) -> SendResult {
        match self.rpc("send", Value::Object(params), timeout).await {
            Ok(result) => match Self::validate_send_result(&result) {
                Ok(timestamp) => {
                    self.track_sent_timestamp(timestamp);
                    SendResult::ok(None)
                }
                Err(message) => {
                    let kind = if message.to_ascii_lowercase().contains("rate")
                        || message.contains("429")
                    {
                        SendErrorKind::RateLimited
                    } else {
                        SendErrorKind::Unknown
                    };
                    SendResult::failed(message, kind)
                }
            },
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn fetch_attachment(&self, id: &str) -> Option<Vec<u8>> {
        let result = self
            .rpc(
                "getAttachment",
                json!({"account": self.config.account, "id": id}),
                Duration::from_secs(30),
            )
            .await
            .ok()?;
        let encoded = match result {
            Value::String(text) => text,
            Value::Object(object) => object.get("data").and_then(Value::as_str)?.to_owned(),
            _ => return None,
        };
        base64_decode(&encoded)
    }

    async fn cache_attachment(
        &self,
        attachment: &Value,
        profile: &Path,
    ) -> Option<MediaAttachment> {
        let id = attachment.get("id").and_then(Value::as_str)?;
        let declared_size = attachment.get("size").and_then(Value::as_u64).unwrap_or(0);
        if declared_size > self.config.max_attachment_bytes {
            return None;
        }
        let bytes = self.fetch_attachment(id).await?;
        if bytes.len() as u64 > self.config.max_attachment_bytes || bytes.is_empty() {
            return None;
        }
        let file_name = attachment
            .get("fileName")
            .or_else(|| attachment.get("filename"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mime = attachment
            .get("contentType")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                file_name
                    .as_deref()
                    .map(mime_for_extension)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "application/octet-stream".to_owned());
        let kind = media_kind_for_mime(&mime);
        let extension = file_name
            .as_deref()
            .and_then(|name| Path::new(name).extension().and_then(|ext| ext.to_str()))
            .map(|ext| format!(".{ext}"))
            .unwrap_or_else(|| media::extension_for_mime(&mime, ".bin"));
        let path = media::cache_media_bytes(profile, kind, &extension, &bytes).ok()?;
        Some(MediaAttachment {
            kind: attachment_type_for_mime(&mime),
            location: path.to_string_lossy().into_owned(),
            mime_type: Some(mime),
            file_name,
        })
    }

    /// Normalize one signal-cli envelope into a gateway event (fetching/caching authorized media).
    pub async fn normalize_envelope(&self, envelope: &Value) -> Option<MessageEvent> {
        let mut envelope_data = envelope.get("envelope").unwrap_or(envelope).clone();
        let is_note_to_self = envelope_data.get("syncMessage").is_some();
        if is_note_to_self {
            let sent = envelope_data
                .pointer("/syncMessage/sentMessage")
                .filter(|value| value.is_object())?
                .clone();
            let destination = sent
                .get("destinationNumber")
                .or_else(|| sent.get("destination"))
                .and_then(Value::as_str);
            let group_id = sent.pointer("/groupInfo/groupId").and_then(Value::as_str);
            if destination != Some(self.config.account.as_str()) && group_id.is_none() {
                return None;
            }
            if let Some(timestamp) = sent.get("timestamp").and_then(Value::as_i64)
                && self.consume_sent_timestamp(timestamp)
            {
                return None;
            }
            if let Some(object) = envelope_data.as_object_mut() {
                object.insert("dataMessage".to_owned(), sent);
            }
        }
        let source_number = envelope_data
            .get("sourceNumber")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let source_uuid = envelope_data
            .get("sourceUuid")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let sender = source_number
            .clone()
            .or_else(|| source_uuid.clone())
            .or_else(|| {
                envelope_data
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })?;
        let sender_name = envelope_data
            .get("sourceName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.remember_recipient(source_number.as_deref(), source_uuid.as_deref());
        if sender == self.config.account && !is_note_to_self {
            return None;
        }
        if self.config.ignore_stories && envelope_data.get("storyMessage").is_some() {
            return None;
        }
        let data_message = envelope_data
            .get("dataMessage")
            .filter(|value| value.is_object())
            .or_else(|| envelope_data.pointer("/editMessage/dataMessage"))
            .cloned()?;
        let group_info = data_message
            .get("groupInfo")
            .filter(|value| value.is_object());
        let group_id = group_info
            .and_then(|info| info.get("groupId"))
            .and_then(Value::as_str);
        let is_group = group_id.is_some();
        if let Some(group_id) = group_id
            && !self.group_allowed(group_id)
        {
            return None;
        }
        let chat_id = match group_id {
            Some(group_id) => format!("group:{group_id}"),
            None => sender.clone(),
        };
        let mut text = data_message
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mentions = data_message
            .get("mentions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !text.is_empty() && !mentions.is_empty() {
            text = render_mentions(&text, &mentions);
        }
        if is_group {
            let account = &self.config.account;
            if self.config.require_mention {
                let mentioned_in_text =
                    !account.is_empty() && text.contains(&format!("@{account}"));
                let mentioned_in_metadata = mentions.iter().any(|mention| {
                    mention.get("number").and_then(Value::as_str) == Some(account.as_str())
                        || mention.get("uuid").and_then(Value::as_str) == Some(account.as_str())
                });
                if !mentioned_in_text && !mentioned_in_metadata {
                    return None;
                }
            }
            if !account.is_empty() {
                text = text.replace(&format!("@{account}"), "");
            }
            text = text.replace("  ", " ").trim().to_owned();
        }
        let quote = data_message.get("quote").filter(|value| value.is_object());
        let reply_to_id = quote.and_then(|quote| {
            quote.get("id").and_then(|id| match id {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
        });
        let reply_to_text = quote
            .and_then(|quote| quote.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let quote_author = quote.and_then(quote_author);
        let _is_own_reply = reply_to_id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .is_some_and(|timestamp| self.remember_quote_timestamp(timestamp))
            || quote_author.as_deref().is_some_and(|author| {
                author == self.config.account
                    || self
                        .recipient_uuid
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&self.config.account).cloned())
                        .as_deref()
                        == Some(author)
            });
        let timestamp_ms: i64 = envelope_data
            .get("timestamp")
            .and_then(Value::as_i64)
            .or_else(|| data_message.get("timestamp").and_then(Value::as_i64))
            .unwrap_or(0);
        let message_id = (timestamp_ms > 0).then(|| timestamp_ms.to_string());

        let mut source = SessionSource::new(PlatformId::new("signal"), chat_id.clone());
        source.chat_name = group_info
            .and_then(|info| info.get("groupName"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| (!sender_name.is_empty()).then(|| sender_name.clone()));
        source.chat_type = if is_group {
            ChatType::Group
        } else {
            ChatType::Dm
        };
        source.user_id = Some(sender.clone());
        source.user_name = Some(if sender_name.is_empty() {
            sender.clone()
        } else {
            sender_name.clone()
        });
        source.message_id = message_id.clone();
        source.is_bot = self.bot_sender(&sender);

        let mut media = Vec::new();
        let mut attachment_notices = Vec::new();
        if let Some(attachments) = data_message.get("attachments").and_then(Value::as_array)
            && self.sender_authorized(&source)
            && let Some(profile) = self.profile.clone()
        {
            for attachment in attachments {
                let label = attachment
                    .get("fileName")
                    .or_else(|| attachment.get("filename"))
                    .and_then(Value::as_str)
                    .unwrap_or("attachment");
                match self.cache_attachment(attachment, &profile).await {
                    Some(cached) => media.push(cached),
                    None => attachment_notices.push(format!("{label}: could not be downloaded")),
                }
            }
        }
        if !attachment_notices.is_empty() {
            let block = format!(
                "[Signal attachment notice]\n{}",
                attachment_notices
                    .iter()
                    .map(|notice| format!("- {notice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            text = if text.trim().is_empty() {
                block
            } else {
                format!("{block}\n\n{text}")
            };
        }
        if text.trim().is_empty() && media.is_empty() {
            return None;
        }
        let message_type = if media.is_empty() && text.trim_start().starts_with('/') {
            MessageType::Command
        } else if media.is_empty() {
            MessageType::Text
        } else {
            let kinds: Vec<MessageType> = media.iter().map(|item| item.kind).collect();
            if kinds.contains(&MessageType::Photo) {
                MessageType::Photo
            } else if kinds.contains(&MessageType::Video) {
                MessageType::Video
            } else if kinds.contains(&MessageType::Voice) || kinds.contains(&MessageType::Audio) {
                MessageType::Voice
            } else {
                MessageType::Document
            }
        };
        if let (Some(message_id), true) = (message_id.clone(), timestamp_ms > 0)
            && let Ok(mut targets) = self.inbound_targets.lock()
        {
            targets.insert(
                (chat_id.clone(), message_id),
                (sender.clone(), timestamp_ms),
            );
        }
        let event = MessageEvent {
            text,
            message_type,
            source,
            message_id,
            media,
            reply_to_message_id: reply_to_id,
            reply_to_text,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp: (timestamp_ms > 0).then(|| timestamp_ms as f64 / 1000.0),
            admission_seq: None,
        };
        let _ = (quote_author, event.reply_to_message_id.is_some());
        Some(event)
    }

    fn bot_sender(&self, sender: &str) -> bool {
        if let Some(value) = self.platform_config.extra.get("bot_users") {
            let listed = match value {
                Value::Array(items) => items.iter().any(|item| item.as_str() == Some(sender)),
                Value::String(text) => crate::authz::allow_set(text)
                    .iter()
                    .any(|item| item == sender),
                _ => false,
            };
            if listed {
                return true;
            }
        }
        self.env_value("SIGNAL_BOT_USERS").is_some_and(|text| {
            crate::authz::allow_set(&text)
                .iter()
                .any(|item| item == sender)
        })
    }

    async fn accept_envelope(&self, envelope: &Value, inbound: &InboundSender) -> bool {
        let inner = envelope.get("envelope").unwrap_or(envelope);
        let timestamp = inner.get("timestamp").and_then(Value::as_i64).unwrap_or(0);
        let sender = inner
            .get("sourceNumber")
            .or_else(|| inner.get("sourceUuid"))
            .or_else(|| inner.get("source"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let key = format!("{sender}:{timestamp}");
        if timestamp != 0 {
            let mut seen = self
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert(&key) {
                return true;
            }
        }
        if let Some(event) = self.normalize_envelope(envelope).await
            && inbound.send(event).await.is_err()
        {
            return false;
        }
        true
    }

    async fn wait_or_stop(
        duration: Duration,
        shutdown: &CancellationToken,
        stop: &CancellationToken,
    ) -> bool {
        tokio::select! {
            () = shutdown.cancelled() => false,
            () = stop.cancelled() => false,
            () = tokio::time::sleep(duration) => true,
        }
    }

    async fn listen_sse(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let initial = Duration::from_millis(self.config.sse_retry_initial_ms.max(1));
        let maximum = Duration::from_millis(self.config.sse_retry_max_ms.max(1));
        let interval = Duration::from_millis(self.config.health_check_interval_ms.max(1));
        let mut backoff = initial;
        let mut health = SseHealth::new(monotonic_ms(), self.config.health_stale_ms);
        loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            let mut url = reqwest::Url::parse(&format!("{}/api/v1/events", self.api()))
                .map_err(|error| anyhow::anyhow!("invalid Signal SSE URL: {error}"))?;
            url.query_pairs_mut()
                .append_pair("account", &self.config.account);
            let response = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                result = self
                    .client
                    .get(url)
                    .header("Accept", "text/event-stream")
                    .send() => result,
            };
            let mut response = match response {
                Ok(response) if response.status().is_success() => response,
                Ok(response) => {
                    let status = response.status().as_u16();
                    if matches!(status, 401 | 403) {
                        bail!("Signal SSE listener rejected by daemon (HTTP {status})");
                    }
                    eprintln!(
                        "[signal] SSE connect failed (HTTP {status}); retrying in {backoff:?}"
                    );
                    if !Self::wait_or_stop(backoff, &shutdown, &stop).await {
                        return Ok(());
                    }
                    backoff = (backoff * 2).min(maximum);
                    continue;
                }
                Err(error) => {
                    eprintln!("[signal] SSE connect failed: {error}; retrying in {backoff:?}");
                    if !Self::wait_or_stop(backoff, &shutdown, &stop).await {
                        return Ok(());
                    }
                    backoff = (backoff * 2).min(maximum);
                    continue;
                }
            };
            backoff = initial;
            health.record_activity(monotonic_ms());
            let mut decoder = SseBuffer::new();
            let mut next_health = tokio::time::Instant::now() + interval;
            let mut reconnect = false;
            while !reconnect {
                let chunk = tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = stop.cancelled() => return Ok(()),
                    result = tokio::time::timeout_at(next_health, response.chunk()) => result,
                };
                let chunk = match chunk {
                    Err(_) => {
                        let now = monotonic_ms();
                        if health.is_stale(now) {
                            let probe = tokio::select! {
                                () = shutdown.cancelled() => return Ok(()),
                                () = stop.cancelled() => return Ok(()),
                                result = self
                                    .client
                                    .get(format!("{}/api/v1/check", self.api()))
                                    .timeout(Duration::from_secs(10))
                                    .send() => result,
                            };
                            match probe {
                                Ok(response) if response.status().is_success() => {
                                    health.mark_daemon_healthy(now);
                                }
                                _ => reconnect = true,
                            }
                        }
                        next_health = tokio::time::Instant::now() + interval;
                        continue;
                    }
                    Ok(Ok(Some(bytes))) => bytes,
                    Ok(Ok(None)) | Ok(Err(_)) => {
                        break;
                    }
                };
                let text = String::from_utf8_lossy(&chunk);
                for line in decoder.push(&text) {
                    match line {
                        SseLine::Comment => health.record_activity(monotonic_ms()),
                        SseLine::Data(data) => {
                            health.record_activity(monotonic_ms());
                            if let Ok(parsed) = serde_json::from_str::<Value>(&data)
                                && !self.accept_envelope(&parsed, &inbound).await
                            {
                                return Ok(());
                            }
                        }
                        SseLine::Other => {}
                    }
                }
            }
            if !Self::wait_or_stop(backoff, &shutdown, &stop).await {
                return Ok(());
            }
            backoff = (backoff * 2).min(maximum);
        }
    }

    async fn receive_once(&self, inbound: &InboundSender) -> Result<(), SignalError> {
        let result = self
            .rpc(
                "receive",
                json!({"account": self.config.account}),
                Duration::from_secs(35),
            )
            .await?;
        let envelopes: Vec<Value> = match result {
            Value::Array(items) => items,
            Value::Object(mut object) => {
                if let Some(Value::Array(items)) = object.remove("envelopes") {
                    items
                } else if object.contains_key("envelope")
                    || object.contains_key("sourceNumber")
                    || object.contains_key("sourceUuid")
                    || object.contains_key("syncMessage")
                {
                    vec![Value::Object(object)]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        for envelope in envelopes {
            if !self.accept_envelope(&envelope, inbound).await {
                break;
            }
        }
        Ok(())
    }

    async fn send_reaction_rpc(
        &self,
        chat_id: &str,
        mut params: serde_json::Map<String, Value>,
    ) -> SendResult {
        self.target_params(&mut params, chat_id, false).await;
        match self
            .rpc(
                "sendReaction",
                Value::Object(params),
                Duration::from_secs(30),
            )
            .await
        {
            Ok(_) => SendResult::ok(None),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    fn reaction_target(&self, chat_id: &str, message_id: &str) -> Option<(String, i64)> {
        if let Ok(targets) = self.inbound_targets.lock()
            && let Some(found) = targets.get(&(chat_id.to_owned(), message_id.to_owned()))
        {
            return Some(found.clone());
        }
        let timestamp = message_id.parse::<i64>().ok()?;
        let author = if chat_id.starts_with("group:") {
            self.config.account.clone()
        } else {
            chat_id.to_owned()
        };
        Some((author, timestamp))
    }

    async fn resolve_media_path(
        &self,
        attachment: &MediaAttachment,
    ) -> Result<(PathBuf, Option<tempfile::NamedTempFile>), SendResult> {
        let location = attachment.location.trim();
        if location.is_empty() {
            return Err(SendResult::failed(
                "media location is empty",
                SendErrorKind::BadFormat,
            ));
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            let policy = FetchPolicy {
                allow_private: self.allow_private_urls,
                max_bytes: self.config.max_attachment_bytes,
                proxy_platform_env: Some("SIGNAL_PROXY"),
                configured_proxy: self.configured_proxy(),
                ..FetchPolicy::default()
            };
            let fetched = match media::fetch_media(&self.client, location, None, &policy).await {
                Ok(fetched) => fetched,
                Err(error) => {
                    let kind = if error.contains("Blocked") {
                        SendErrorKind::Forbidden
                    } else {
                        SendErrorKind::BadFormat
                    };
                    return Err(SendResult::failed(error, kind));
                }
            };
            if fetched.bytes.len() as u64 > self.config.max_attachment_bytes {
                return Err(SendResult::failed(
                    format!(
                        "media exceeds Signal limit ({} > {} bytes)",
                        fetched.bytes.len(),
                        self.config.max_attachment_bytes
                    ),
                    SendErrorKind::TooLong,
                ));
            }
            let mime = fetched
                .content_type
                .clone()
                .or_else(|| attachment.mime_type.clone())
                .unwrap_or_else(|| "application/octet-stream".to_owned());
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
            if let Some(profile) = self.profile.clone() {
                let extension = Path::new(&filename)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| format!(".{ext}"))
                    .unwrap_or_else(|| media::extension_for_mime(&mime, ".bin"));
                match media::cache_media_bytes(
                    &profile,
                    media_kind_for_mime(&mime),
                    &extension,
                    &fetched.bytes,
                ) {
                    Ok(cached) => Ok((cached, None)),
                    Err(error) => Err(SendResult::failed(
                        format!("cannot cache media: {error}"),
                        SendErrorKind::Unknown,
                    )),
                }
            } else {
                let mut temporary = match tempfile::NamedTempFile::new() {
                    Ok(file) => file,
                    Err(error) => {
                        return Err(SendResult::failed(
                            format!("cannot stage media: {error}"),
                            SendErrorKind::Unknown,
                        ));
                    }
                };
                use std::io::Write as _;
                if let Err(error) = temporary.write_all(&fetched.bytes) {
                    return Err(SendResult::failed(
                        format!("cannot stage media: {error}"),
                        SendErrorKind::Unknown,
                    ));
                }
                let staged = temporary.path().to_owned();
                Ok((staged, Some(temporary)))
            }
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return Err(SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                ));
            }
            if let Some(policy) = &self.media_policy {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0);
                if policy.validate(path_text, now).is_none() {
                    return Err(SendResult::failed(
                        format!("media delivery blocked by policy: {path_text}"),
                        SendErrorKind::Forbidden,
                    ));
                }
            }
            let Ok(metadata) = std::fs::metadata(path) else {
                return Err(SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                ));
            };
            if metadata.len() > self.config.max_attachment_bytes {
                return Err(SendResult::failed(
                    format!(
                        "media too large ({} > {} bytes)",
                        metadata.len(),
                        self.config.max_attachment_bytes
                    ),
                    SendErrorKind::TooLong,
                ));
            }
            Ok((path.to_owned(), None))
        }
    }

    async fn media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        let (path, temp_guard) = match self.resolve_media_path(attachment).await {
            Ok(resolved) => resolved,
            Err(failed) => return failed,
        };
        let now = epoch_secs();
        let wait = self
            .attachment_scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acquire_delay(1, now)
            .unwrap_or(0.0);
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        let mut params = serde_json::Map::new();
        params.insert("account".to_owned(), json!(self.config.account));
        params.insert("message".to_owned(), json!(caption.unwrap_or_default()));
        params.insert(
            "attachments".to_owned(),
            json!([path.to_string_lossy().into_owned()]),
        );
        self.target_params(&mut params, chat_id, true).await;
        let result = self.send_rpc(params, Duration::from_secs(90)).await;
        drop(temp_guard);
        if let Ok(mut scheduler) = self.attachment_scheduler.lock() {
            let finished = epoch_secs();
            if result.success {
                scheduler.report_rpc_duration(1, finished);
            } else if result.error_kind == Some(SendErrorKind::RateLimited) {
                scheduler.feedback(result.retry_after_secs, finished);
            }
        }
        result
    }

    /// Send a batch of images/paths in Signal `send` RPC chunks of at most 32 attachments,
    /// pacing through the attachment scheduler and retrying a rate-limited batch once.
    pub async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        _metadata: Option<&Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut guards: Vec<Option<tempfile::NamedTempFile>> = Vec::new();
        for (location, _alt) in images {
            let attachment = MediaAttachment {
                kind: MessageType::Photo,
                location: location.clone(),
                mime_type: None,
                file_name: None,
            };
            match self.resolve_media_path(&attachment).await {
                Ok((path, guard)) => {
                    paths.push(path);
                    guards.push(guard);
                }
                Err(error) => {
                    eprintln!(
                        "[signal] skipping batch image {location}: {}",
                        error.error.unwrap_or_else(|| "invalid media".to_owned())
                    );
                }
            }
        }
        if paths.is_empty() {
            return SendResult::failed("no valid images in batch", SendErrorKind::BadFormat);
        }
        let mut delivered = false;
        let mut last_error: Option<SendResult> = None;
        for chunk in paths.chunks(MAX_ATTACHMENTS_PER_MSG) {
            let n = chunk.len();
            let wait = {
                let now = epoch_secs();
                self.attachment_scheduler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .acquire_delay(n, now)
                    .unwrap_or(0.0)
            };
            if wait >= PACING_NOTICE_THRESHOLD_SECONDS {
                let _ = self
                    .send(
                        chat_id,
                        &format!(
                            "⏳ Signal attachment pacing: waiting about {}s before the next batch",
                            wait.round() as u64
                        ),
                        None,
                        None,
                    )
                    .await;
            }
            if wait > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            }
            let mut params = serde_json::Map::new();
            params.insert("account".to_owned(), json!(self.config.account));
            params.insert("message".to_owned(), json!(""));
            params.insert(
                "attachments".to_owned(),
                json!(
                    chunk
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                ),
            );
            self.target_params(&mut params, chat_id, true).await;
            let mut batch_delivered = false;
            for attempt in 1..=MAX_ATTEMPTS {
                let result = self.send_rpc(params.clone(), Duration::from_secs(90)).await;
                let finished = epoch_secs();
                if result.success {
                    if let Ok(mut scheduler) = self.attachment_scheduler.lock() {
                        scheduler.report_rpc_duration(n, finished);
                    }
                    batch_delivered = true;
                    break;
                }
                let rate_limited = result.error_kind == Some(SendErrorKind::RateLimited);
                if rate_limited && let Ok(mut scheduler) = self.attachment_scheduler.lock() {
                    scheduler.feedback(result.retry_after_secs, finished);
                }
                last_error = Some(result);
                if !rate_limited || attempt >= MAX_ATTEMPTS {
                    break;
                }
            }
            delivered |= batch_delivered;
        }
        drop(guards);
        if delivered {
            SendResult::ok(None)
        } else {
            last_error.unwrap_or_else(|| {
                SendResult::failed(
                    "all Signal attachment batches failed",
                    SendErrorKind::Unknown,
                )
            })
        }
    }
}

fn epoch_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn monotonic_ms() -> u64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    u64::try_from(START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[async_trait]
impl Platform for SignalPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("signal")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.config.max_message_length),
            length_unit: LengthUnit::Utf16,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let response = self
            .client
            .get(format!("{}/api/v1/check", self.api()))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("signal-cli health check failed")?;
        if !response.status().is_success() {
            bail!(
                "signal-cli health check failed (HTTP {})",
                response.status().as_u16()
            );
        }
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
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        if self.config.receive_mode == "sse" {
            return self.listen_sse(inbound, shutdown).await;
        }
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let interval = Duration::from_millis(self.config.poll_interval_ms.max(1));
        let mut backoff = Duration::from_millis(self.config.poll_interval_ms.max(1));
        loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            let result = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                result = self.receive_once(&inbound) => result,
            };
            match result {
                Ok(()) => {
                    backoff = interval;
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(interval) => {}
                    }
                }
                Err(error) => {
                    eprintln!("[signal] receive failed: {error}; retrying in {backoff:?}");
                    let wait = error
                        .retry_after
                        .map_or(backoff, |seconds| Duration::from_secs_f64(seconds.max(1.0)));
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(wait) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            return SendResult::ok(None);
        }
        let (plain, styles) = markdown_to_signal(content);
        let chunks = split_signal_chunks(&plain, &styles, self.config.max_message_length.max(1));
        for (index, (text, chunk_styles)) in chunks.iter().enumerate() {
            let mut params = serde_json::Map::new();
            params.insert("account".to_owned(), json!(self.config.account));
            self.target_params(&mut params, chat_id, true).await;
            params.insert("message".to_owned(), json!(text));
            if chunk_styles.len() == 1 {
                params.insert("textStyle".to_owned(), json!(chunk_styles[0]));
            } else if !chunk_styles.is_empty() {
                params.insert("textStyles".to_owned(), json!(chunk_styles));
            }
            if index == 0
                && let Some(reply_to) = reply_to
                && let Ok(timestamp) = reply_to.trim().parse::<i64>()
            {
                params.insert("quoteTimestamp".to_owned(), json!(timestamp));
                let author = metadata
                    .and_then(|metadata| {
                        metadata
                            .get("reply_author")
                            .or_else(|| metadata.get("quote_author"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if chat_id.starts_with("group:") {
                            self.config.account.clone()
                        } else {
                            chat_id.to_owned()
                        }
                    });
                params.insert("quoteAuthor".to_owned(), json!(author));
                if let Some(reply_text) = metadata.and_then(|metadata| {
                    metadata
                        .get("reply_text")
                        .or_else(|| metadata.get("quote_text"))
                        .and_then(Value::as_str)
                }) {
                    params.insert("quoteMessage".to_owned(), json!(reply_text));
                }
            }
            let result = self.send_rpc(params, Duration::from_secs(60)).await;
            if !result.success {
                return result;
            }
        }
        SendResult::ok(None)
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let mut params = serde_json::Map::new();
        params.insert("account".to_owned(), json!(self.config.account));
        self.target_params(&mut params, chat_id, true).await;
        let _ = self
            .rpc("sendTyping", Value::Object(params), Duration::from_secs(15))
            .await;
        Ok(())
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.media_with(chat_id, attachment, caption).await
    }

    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        SignalPlatform::send_multiple_images(self, chat_id, images, metadata).await
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let Some((author, timestamp)) = self.reaction_target(chat_id, message_id) else {
            return SendResult::failed(
                "no tracked Signal message for reaction",
                SendErrorKind::NotFound,
            );
        };
        let mut params = serde_json::Map::new();
        params.insert("account".to_owned(), json!(self.config.account));
        params.insert("emoji".to_owned(), json!(emoji));
        params.insert("targetAuthor".to_owned(), json!(author));
        params.insert("targetTimestamp".to_owned(), json!(timestamp));
        self.send_reaction_rpc(chat_id, params).await
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, _emoji: &str) -> SendResult {
        let Some((author, timestamp)) = self.reaction_target(chat_id, message_id) else {
            return SendResult::failed(
                "no tracked Signal message for reaction",
                SendErrorKind::NotFound,
            );
        };
        let mut params = serde_json::Map::new();
        params.insert("account".to_owned(), json!(self.config.account));
        params.insert("emoji".to_owned(), json!(""));
        params.insert("targetAuthor".to_owned(), json!(author));
        params.insert("targetTimestamp".to_owned(), json!(timestamp));
        params.insert("remove".to_owned(), json!(true));
        self.send_reaction_rpc(chat_id, params).await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        if chat_id.starts_with("group:") {
            return json!({"name": chat_id, "type": "group", "chat_id": chat_id});
        }
        let name = self
            .rpc(
                "getContact",
                json!({"account": self.config.account, "contactAddress": chat_id}),
                Duration::from_secs(15),
            )
            .await
            .ok()
            .and_then(|result| {
                result
                    .get("name")
                    .or_else(|| result.get("profileName"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| chat_id.to_owned());
        json!({"name": name, "type": "dm", "chat_id": chat_id})
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        if !self.config.reactions {
            return;
        }
        let Some(message_id) = event.message_id.as_deref() else {
            return;
        };
        let result = self.react(&event.source.chat_id, message_id, "👀").await;
        if result.success
            && let Ok(mut pending) = self.pending_reactions.lock()
        {
            pending.insert((event.source.chat_id.clone(), message_id.to_owned()), true);
        }
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        if !self.config.reactions {
            return;
        }
        let Some(message_id) = event.message_id.as_deref() else {
            return;
        };
        let had_eyes = self
            .pending_reactions
            .lock()
            .ok()
            .and_then(|mut pending| {
                pending.remove(&(event.source.chat_id.clone(), message_id.to_owned()))
            })
            .unwrap_or(false);
        if !had_eyes {
            return;
        }
        let _ = self
            .remove_reaction(&event.source.chat_id, message_id, "👀")
            .await;
        let _ = self
            .react(
                &event.source.chat_id,
                message_id,
                if success { "✅" } else { "❌" },
            )
            .await;
    }
}

/// Registry entry: enabled with `SIGNAL_HTTP_URL` + `SIGNAL_ACCOUNT` or a `platforms.signal` block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "signal",
        "Signal",
        PlatformSource::Builtin,
        &["SIGNAL_HTTP_URL", "SIGNAL_ACCOUNT"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = SignalConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[signal] http_url and account are required");
                return None;
            }
            match SignalPlatform::new(parsed) {
                Ok(mut platform) => {
                    platform = platform.with_extra(config.extra.clone());
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    let allow_private = config
                        .extra
                        .get("allow_private_urls")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    platform = platform.with_allow_private_urls(allow_private);
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[signal] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_signal)
}

#[cfg(test)]
mod tests;
