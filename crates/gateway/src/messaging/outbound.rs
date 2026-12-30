//! Shared outbound send semantics modelled on upstream `gateway/outbound/` (`send.py`,
//! `senders.py`, `targets.py`) and `gateway/platforms/base.py` (`extract_media`).
//!
//! Target resolution, `MEDIA:` directive extraction, caption splitting and error sanitization
//! live here so the CLI `hermes send` command and the gateway delivery bridge share one
//! implementation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::platform::{MessageType, PlatformCapabilities};
use crate::settings::GatewaySettings;

/// Native caption limit (chars): conservative shared ceiling (upstream `_DEFAULT_CAPTION_LIMIT`).
pub const DEFAULT_CAPTION_LIMIT: usize = 4096;
/// Bounded adapter/plugin error detail returned to callers (upstream `_bounded_send_error`).
pub const MAX_ERROR_CHARS: usize = 900;

const IMAGE_EXTS: &[&str] = &[".jpg", ".jpeg", ".png", ".webp", ".gif"];
const VIDEO_EXTS: &[&str] = &[".mp4", ".mov", ".avi", ".mkv", ".webm", ".3gp"];
const AUDIO_EXTS: &[&str] = &[".ogg", ".opus", ".mp3", ".m2a", ".wav", ".m4a", ".flac"];
const VOICE_EXTS: &[&str] = &[".ogg", ".opus"];
const CAPTIONABLE_EXTS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".mp4", ".mov", ".avi", ".mkv", ".webm", ".3gp",
    ".pdf", ".doc", ".docx", ".txt", ".md", ".csv", ".xlsx", ".zip",
];
const PHONE_PLATFORMS: &[&str] = &["photon", "signal", "sms", "whatsapp"];

static MEDIA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)MEDIA:\s*(?:"([^"\n]+)"|'([^'\n]+)'|`([^`\n]+)`|([^\s`'"<>]+))"#)
        .expect("media directive pattern")
});
static URL_SECRET_QUERY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)([?&](?:access_token|api[_-]?key|auth[_-]?token|token|signature|sig)=)([^&#\s]+)",
    )
    .expect("url secret pattern")
});
static GENERIC_SECRET_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(access_token|api[_-]?key|auth[_-]?token|signature|sig)\s*=\s*([^\s,;]+)")
        .expect("generic secret pattern")
});
static E164_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\+(\d{7,15})\s*$").expect("e164"));

/// One `MEDIA:<path>` attachment extracted from an outgoing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundAttachment {
    pub path: PathBuf,
    /// `[[audio_as_voice]]` requested voice-note delivery.
    pub is_voice: bool,
    /// `[[as_document]]` forced document delivery (unmodified upload).
    pub as_document: bool,
}

/// Result of extracting media directives from an outgoing body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaExtraction {
    pub cleaned_text: String,
    pub attachments: Vec<OutboundAttachment>,
    /// Sensitive path-policy refusals; surfaced as `media_dropped`/partial failure.
    pub dropped: Vec<String>,
}

fn expand_home(raw: &str) -> Option<PathBuf> {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        return Some(PathBuf::from(home).join(rest));
    }
    if raw == "~" {
        return None;
    }
    Some(PathBuf::from(raw))
}

/// Extract `MEDIA:<path>` directives, strip them (and `[[audio_as_voice]]`/`[[as_document]]`)
/// from the outgoing text, and validate paths as existing absolute regular files (shell/metadata
/// paths are refused fail-closed). Dropped references are reported per-file.
pub fn extract_media(content: &str) -> MediaExtraction {
    let has_voice = content.contains("[[audio_as_voice]]");
    let has_document = content.contains("[[as_document]]");
    let mut cleaned = content
        .replace("[[audio_as_voice]]", "")
        .replace("[[as_document]]", "");
    let mut spans = Vec::new();
    let mut attachments: Vec<OutboundAttachment> = Vec::new();
    let mut dropped = Vec::new();
    for captures in MEDIA_RE.captures_iter(&cleaned) {
        let Some(full) = captures.get(0) else {
            continue;
        };
        spans.push(full.range());
        let raw = (1..=4)
            .find_map(|index| captures.get(index).map(|value| value.as_str()))
            .unwrap_or("")
            .trim();
        if raw.contains('\0') {
            dropped.push("attachment dropped by media path policy: path contains NUL".to_owned());
            continue;
        }
        let Some(candidate) = expand_home(raw) else {
            dropped.push(format!("attachment dropped by media path policy: {raw}"));
            continue;
        };
        if !candidate.is_absolute() {
            dropped.push(format!("attachment dropped by media path policy: {raw}"));
            continue;
        }
        let resolved = std::fs::canonicalize(&candidate).ok();
        let regular = resolved
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .is_some_and(|metadata| metadata.is_file());
        if !regular {
            dropped.push(format!("attachment dropped by media path policy: {raw}"));
            continue;
        }
        let path = resolved.unwrap_or(candidate);
        if !attachments.iter().any(|existing| existing.path == path) {
            attachments.push(OutboundAttachment {
                path,
                is_voice: has_voice,
                as_document: has_document,
            });
        }
    }
    if !spans.is_empty() {
        let mut out = String::new();
        let mut cursor = 0;
        for range in spans {
            if range.start >= cursor {
                out.push_str(&cleaned[cursor..range.start]);
                cursor = range.end;
            }
        }
        out.push_str(&cleaned[cursor..]);
        cleaned = out;
    }
    while cleaned.contains("\n\n\n") {
        cleaned = cleaned.replace("\n\n\n", "\n\n");
    }
    MediaExtraction {
        cleaned_text: cleaned.trim().to_owned(),
        attachments,
        dropped,
    }
}

/// Plain tuple form used by cron delivery: `(cleaned_text, media_paths, dropped_errors)`.
pub fn extract_media_paths(content: &str) -> (String, Vec<PathBuf>, Vec<String>) {
    let extracted = extract_media(content);
    let paths = extracted
        .attachments
        .into_iter()
        .map(|attachment| attachment.path)
        .collect();
    (extracted.cleaned_text, paths, extracted.dropped)
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Decide whether text rides on a single captionable media bubble (upstream
/// `_media_caption_split`). `(caption, separate_text)`.
pub fn media_caption_split(
    text: &str,
    attachments: &[OutboundAttachment],
    max_caption_len: usize,
) -> (Option<String>, String) {
    let stripped = text.trim();
    if stripped.is_empty() || attachments.len() != 1 {
        return (None, text.to_owned());
    }
    let attachment = &attachments[0];
    let ext = extension(&attachment.path);
    if stripped.chars().count() > max_caption_len
        || attachment.is_voice
        || !CAPTIONABLE_EXTS.contains(&ext.as_str())
    {
        return (None, text.to_owned());
    }
    (Some(stripped.to_owned()), String::new())
}

/// Map a file path + flags to the platform-neutral media attachment kind.
pub fn attachment_kind(path: &Path, is_voice: bool, force_document: bool) -> MessageType {
    if force_document {
        return MessageType::Document;
    }
    let ext = extension(path);
    if IMAGE_EXTS.contains(&ext.as_str()) {
        return MessageType::Photo;
    }
    if VIDEO_EXTS.contains(&ext.as_str()) {
        return MessageType::Video;
    }
    if is_voice || VOICE_EXTS.contains(&ext.as_str()) {
        return MessageType::Voice;
    }
    if AUDIO_EXTS.contains(&ext.as_str()) {
        return MessageType::Audio;
    }
    MessageType::Document
}

/// True for `$platform:...` unknown imports/missing config error wording.
pub fn unknown_platform_error(platform: &str) -> String {
    format!("Unknown platform: {platform}")
}

/// One resolved outbound destination (`platform:chat_id[:thread_id]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    /// True when the bare platform name resolved to the configured/env home channel.
    pub used_home_channel: bool,
}

fn home_env_var(platform: &str) -> String {
    if platform == "email" {
        return "EMAIL_HOME_ADDRESS".to_owned();
    }
    let mut name = String::new();
    for ch in platform.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name.push_str("_HOME_CHANNEL");
    name
}

/// Resolve a bare platform's home channel from config or the profile environment.
pub fn home_channel(
    settings: &GatewaySettings,
    platform: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, Option<String>)> {
    let platform = platform.trim().to_ascii_lowercase();
    let env_var = home_env_var(&platform);
    let env_chat = env(&env_var)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let config_home = settings.home_channel(&platform);
    let chat_id = env_chat
        .clone()
        .or_else(|| config_home.as_ref().map(|home| home.chat_id.clone()))
        .or_else(|| match platform.as_str() {
            "irc" => env("IRC_CHANNEL")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            "ntfy" => env("NTFY_TOPIC")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            _ => None,
        })?;
    let mut thread_id = if platform == "telegram" {
        env("TELEGRAM_CRON_THREAD_ID")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    if thread_id.is_none() {
        thread_id = env(&format!("{env_var}_THREAD_ID"))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
    }
    if thread_id.is_none() && env_chat.is_none() {
        thread_id = config_home.and_then(|home| home.thread_id);
    }
    Some((chat_id, thread_id))
}

fn parse_target_ref(platform: &str, target_ref: &str) -> (String, Option<String>) {
    let target_ref = target_ref.trim();
    if platform == "matrix" {
        if let Some(index) = target_ref.rfind(":$") {
            return (
                target_ref[..index].to_owned(),
                Some(target_ref[index + 1..].to_owned()),
            );
        }
        return (target_ref.to_owned(), None);
    }
    if matches!(platform, "signal" | "teams" | "simplex" | "email")
        || (PHONE_PLATFORMS.contains(&platform) && E164_RE.is_match(target_ref))
        || target_ref.starts_with("user:")
        || target_ref.starts_with("user_name:")
    {
        return (target_ref.to_owned(), None);
    }
    let mut parts = target_ref.splitn(3, ':');
    let chat_id = parts.next().unwrap_or_default().trim().to_owned();
    let thread_id = parts
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    (chat_id, thread_id)
}

/// Resolve a CLI/tool target string (`platform`, `platform:chat`, `platform:chat:thread`) against
/// the profile's config/env home channels. Unknown platform names are rejected by the caller via
/// the registry; this function validates the shape and resolves homes.
pub fn resolve_target(
    raw: &str,
    settings: &GatewaySettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedTarget, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("target is required".to_owned());
    }
    let (platform, target_ref) = match raw.split_once(':') {
        Some((platform, rest)) => (platform.trim().to_ascii_lowercase(), Some(rest.trim())),
        None => (raw.to_ascii_lowercase(), None),
    };
    if platform.is_empty() {
        return Err(format!("invalid target {raw:?}"));
    }
    if let Some(target_ref) = target_ref.filter(|rest| !rest.is_empty()) {
        let (chat_id, thread_id) = parse_target_ref(&platform, target_ref);
        if chat_id.is_empty() {
            return Err(format!("target {raw:?} is missing a chat id"));
        }
        return Ok(ResolvedTarget {
            platform,
            chat_id,
            thread_id,
            used_home_channel: false,
        });
    }
    let Some((chat_id, thread_id)) = home_channel(settings, &platform, env) else {
        let env_var = home_env_var(&platform);
        return Err(format!(
            "No home channel set for {platform} to determine where to send the message. \
             Either specify a channel directly with '{platform}:CHANNEL_NAME', or set a home \
             channel via: hermes config set {env_var} <channel_id>"
        ));
    };
    Ok(ResolvedTarget {
        platform,
        chat_id,
        thread_id,
        used_home_channel: true,
    })
}

/// Bound untrusted adapter/plugin error detail returned to callers.
pub fn bounded_send_error(detail: &str) -> String {
    let detail = if detail.trim().is_empty() {
        "send failed"
    } else {
        detail.trim()
    };
    if detail.chars().count() <= MAX_ERROR_CHARS {
        detail.to_owned()
    } else {
        let mut out: String = detail
            .chars()
            .take(MAX_ERROR_CHARS.saturating_sub(3))
            .collect();
        out.push_str("...");
        out
    }
}

/// Redact secrets from error text before surfacing it to users/models (upstream
/// `_sanitize_error_text`): strips sensitive values, then masks URL query/generic assignments.
pub fn sanitize_error_text(text: &str) -> String {
    let redacted = hermes_tools::redact::redact_sensitive_text(text, true);
    let redacted = URL_SECRET_QUERY_RE.replace_all(&redacted, "${1}***");
    GENERIC_SECRET_ASSIGN_RE
        .replace_all(&redacted, "${1}=***")
        .into_owned()
}

/// Standardized `{"error": ...}` payload with redacted content.
pub fn error_payload(message: &str) -> Value {
    serde_json::json!({"error": sanitize_error_text(message)})
}

/// Outbound send options shared by the CLI and messaging bridge.
#[derive(Debug, Clone, Default)]
pub struct OutboundOptions {
    pub mentions: Vec<String>,
    pub notify: Option<bool>,
    pub force_document: bool,
    pub job_id: Option<String>,
}

/// Result of one outbound send (text + media), with upstream-compatible JSON projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundSendResult {
    pub success: bool,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub message_id: Option<String>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub media_dropped: Vec<String>,
    pub media_delivered: bool,
    pub partial_success: bool,
    pub partial_overflow: bool,
    pub delivered_chunks: usize,
    pub total_chunks: usize,
    pub note: Option<String>,
    pub filtered: Option<String>,
    pub skipped: Option<String>,
}

impl OutboundSendResult {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(sanitize_error_text(&message.into())),
            ..Self::default()
        }
    }

    /// JSON payload matching upstream `send_message_tool`/`_emit_result` shapes.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(error) = &self.error {
            map.insert("error".to_owned(), Value::String(error.clone()));
        } else if self.success {
            map.insert("success".to_owned(), Value::Bool(true));
        }
        if let Some(platform) = &self.platform {
            map.insert("platform".to_owned(), Value::String(platform.clone()));
        }
        if let Some(chat_id) = &self.chat_id {
            map.insert("chat_id".to_owned(), Value::String(chat_id.clone()));
        }
        if let Some(message_id) = &self.message_id {
            map.insert("message_id".to_owned(), Value::String(message_id.clone()));
        }
        if self.media_delivered {
            map.insert("media_delivered".to_owned(), Value::Bool(true));
        }
        if !self.warnings.is_empty() {
            map.insert(
                "warnings".to_owned(),
                Value::Array(
                    self.warnings
                        .iter()
                        .map(|warning| Value::String(warning.clone()))
                        .collect(),
                ),
            );
        }
        if !self.media_dropped.is_empty() {
            map.insert(
                "media_dropped".to_owned(),
                Value::Array(
                    self.media_dropped
                        .iter()
                        .map(|item| Value::String(item.clone()))
                        .collect(),
                ),
            );
        }
        if self.partial_success {
            map.insert("partial_success".to_owned(), Value::Bool(true));
        }
        if self.partial_overflow {
            map.insert("partial_overflow".to_owned(), Value::Bool(true));
            map.insert(
                "delivered_chunks".to_owned(),
                Value::from(self.delivered_chunks as u64),
            );
            map.insert(
                "total_chunks".to_owned(),
                Value::from(self.total_chunks as u64),
            );
        }
        if let Some(note) = &self.note {
            map.insert("note".to_owned(), Value::String(note.clone()));
        }
        if let Some(filtered) = &self.filtered {
            map.insert("filtered".to_owned(), Value::String(filtered.clone()));
        }
        if let Some(skipped) = &self.skipped {
            map.insert("skipped".to_owned(), Value::String(skipped.clone()));
        }
        Value::Object(map)
    }
}

/// Length of a text under a capability's unit (used for chunk/caption decisions).
pub fn measure_for_capabilities(capabilities: &PlatformCapabilities, text: &str) -> usize {
    capabilities.length_unit.measure(text)
}

/// Validate and normalize WhatsApp mention recipients; rejects non-ASCII/non-numeric values.
pub fn normalize_mentions(platform: &str, mentions: &[String]) -> Result<Vec<String>, String> {
    if mentions.is_empty() {
        return Ok(Vec::new());
    }
    if !platform.trim().eq_ignore_ascii_case("whatsapp") {
        return Err("--mention is only supported for WhatsApp targets".to_owned());
    }
    let mut normalized = Vec::new();
    let mut invalid = Vec::new();
    for mention in mentions {
        let jid = crate::whatsapp_bridge::normalize_whatsapp_mention_jid(mention);
        if jid.is_empty() {
            invalid.push(mention.clone());
        } else if !normalized.contains(&jid) {
            normalized.push(jid);
        }
    }
    if !invalid.is_empty() {
        return Err(format!(
            "invalid --mention value(s): {}. Use a phone number or participant JID.",
            invalid.join(", ")
        ));
    }
    Ok(normalized)
}

/// A `(platform, chat_id)` map of discovered home targets used by `hermes send --list`.
pub fn configured_home_targets(
    settings: &GatewaySettings,
    env: &dyn Fn(&str) -> Option<String>,
    platforms: &[String],
) -> BTreeMap<String, Vec<Value>> {
    let mut out = BTreeMap::new();
    for platform in platforms {
        let platform = platform.trim().to_ascii_lowercase();
        if matches!(platform.as_str(), "local" | "api_server" | "webhook") {
            continue;
        }
        let entries = home_channel(settings, &platform, env)
            .map(|(chat_id, _thread)| {
                vec![serde_json::json!({
                    "id": chat_id,
                    "name": "home",
                })]
            })
            .unwrap_or_default();
        out.insert(platform, entries);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known_home_settings() -> GatewaySettings {
        GatewaySettings::from_config(
            &serde_json::json!({
                "platforms": {
                    "telegram": {"home_channel": {"chat_id": "42", "thread_id": "7"}},
                    "slack": {"home_channel": "C123"},
                }
            }),
            &|_| None,
        )
    }

    #[test]
    fn extracts_media_preserves_text_and_flags() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("shot.png");
        std::fs::write(&image, b"png").unwrap();
        let missing = directory.path().join("missing.png");
        let content = format!(
            "before [[as_document]] MEDIA:{} [[audio_as_voice]] after\nMEDIA:{}",
            image.display(),
            missing.display()
        );
        let extracted = extract_media(&content);
        assert_eq!(extracted.attachments.len(), 1);
        assert_eq!(extracted.attachments[0].path, image.canonicalize().unwrap());
        assert!(extracted.attachments[0].as_document);
        assert!(extracted.attachments[0].is_voice);
        assert_eq!(
            extracted
                .cleaned_text
                .split_whitespace()
                .collect::<Vec<_>>(),
            vec!["before", "after"]
        );
        assert_eq!(extracted.dropped.len(), 1);
        assert!(extracted.dropped[0].starts_with("attachment dropped by media path policy:"));
    }

    #[test]
    fn relative_and_nul_media_paths_are_dropped() {
        let extracted = extract_media("hi MEDIA:relative/path.png MEDIA:bad\0path");
        assert!(extracted.attachments.is_empty());
        assert_eq!(extracted.dropped.len(), 2);
        assert_eq!(extracted.cleaned_text, "hi");
    }

    #[test]
    fn caption_split_only_for_single_captionable_attachment() {
        let image = OutboundAttachment {
            path: PathBuf::from("/tmp/photo.png"),
            is_voice: false,
            as_document: false,
        };
        assert_eq!(
            media_caption_split("  hello  ", std::slice::from_ref(&image), 4096),
            (Some("hello".to_owned()), String::new())
        );
        let long = "x".repeat(20);
        assert_eq!(
            media_caption_split(&long, std::slice::from_ref(&image), 10),
            (None, long)
        );
        let voice = OutboundAttachment {
            is_voice: true,
            ..image.clone()
        };
        assert_eq!(
            media_caption_split("hello", &[voice], 4096),
            (None, "hello".to_owned())
        );
        assert_eq!(
            media_caption_split("hello", &[image.clone(), image.clone()], 4096),
            (None, "hello".to_owned())
        );
        let audio = OutboundAttachment {
            path: PathBuf::from("/tmp/sound.ogg"),
            is_voice: false,
            as_document: false,
        };
        assert_eq!(
            media_caption_split("hello", &[audio], 4096),
            (None, "hello".to_owned())
        );
    }

    #[test]
    fn target_resolution_handles_homes_and_platform_shapes() {
        let settings = known_home_settings();
        let env = |name: &str| match name {
            "DISCORD_HOME_CHANNEL" => Some("D9".to_owned()),
            _ => None,
        };
        let telegram = resolve_target("telegram", &settings, &env).unwrap();
        assert_eq!(telegram.chat_id, "42");
        assert_eq!(telegram.thread_id.as_deref(), Some("7"));
        assert!(telegram.used_home_channel);
        let discord = resolve_target("discord", &settings, &env).unwrap();
        assert_eq!(discord.chat_id, "D9");
        let missing = resolve_target("fixmissing", &settings, &env).unwrap_err();
        assert!(missing.contains("FIXMISSING_HOME_CHANNEL"));
        let matrix = resolve_target("matrix:!room:example.org:$evt", &settings, &env).unwrap();
        assert_eq!(matrix.chat_id, "!room:example.org");
        assert_eq!(matrix.thread_id.as_deref(), Some("$evt"));
        let signal = resolve_target("signal:group:7", &settings, &env).unwrap();
        assert_eq!(signal.chat_id, "group:7");
        let sms = resolve_target("sms:+15551234567", &settings, &env).unwrap();
        assert_eq!(sms.chat_id, "+15551234567");
        let threaded = resolve_target("telegram:-100:55", &settings, &env).unwrap();
        assert_eq!(threaded.chat_id, "-100");
        assert_eq!(threaded.thread_id.as_deref(), Some("55"));
        assert!(!threaded.used_home_channel);
        let slack_user = resolve_target("slack:user:U12345", &settings, &env).unwrap();
        assert_eq!(slack_user.chat_id, "user:U12345");
        assert_eq!(slack_user.thread_id, None);
    }

    #[test]
    fn error_sanitization_redacts_url_and_generic_secrets() {
        let sanitized = sanitize_error_text(
            "failed https://example.test/x?access_token=abc123&x=1 api_key=secret",
        );
        assert!(sanitized.contains("access_token=***"));
        assert!(!sanitized.contains("abc123"));
        assert!(sanitized.contains("api_key=***"));
        assert!(!sanitized.contains("secret"));
        let bounded = bounded_send_error(&"x".repeat(2000));
        assert_eq!(bounded.chars().count(), MAX_ERROR_CHARS);
        assert!(bounded.ends_with("..."));
    }

    #[test]
    fn mentions_validate_whatsapp_jids_and_deduplicate() {
        let accepted = normalize_mentions(
            "whatsapp",
            &["15550000001".to_owned(), "+15550000001".to_owned()],
        )
        .unwrap();
        assert_eq!(accepted, vec!["15550000001@s.whatsapp.net".to_owned()]);
        assert!(normalize_mentions("telegram", &["15550000001".to_owned()]).is_err());
        assert!(normalize_mentions("whatsapp", &["not-a-phone".to_owned()]).is_err());
        assert!(normalize_mentions("whatsapp", &["\u{0661}".to_owned()]).is_err());
    }

    #[test]
    fn attachment_kind_maps_extensions_and_flags() {
        assert_eq!(
            attachment_kind(Path::new("/a/photo.PNG"), false, false),
            MessageType::Photo
        );
        assert_eq!(
            attachment_kind(Path::new("/a/photo.png"), false, true),
            MessageType::Document
        );
        assert_eq!(
            attachment_kind(Path::new("/a/clip.mp4"), false, false),
            MessageType::Video
        );
        assert_eq!(
            attachment_kind(Path::new("/a/note.ogg"), false, false),
            MessageType::Voice
        );
        assert_eq!(
            attachment_kind(Path::new("/a/song.mp3"), false, false),
            MessageType::Audio
        );
        assert_eq!(
            attachment_kind(Path::new("/a/report.pdf"), false, false),
            MessageType::Document
        );
    }

    #[test]
    fn result_json_matches_upstream_shapes() {
        let success = OutboundSendResult {
            success: true,
            platform: Some("telegram".into()),
            chat_id: Some("42".into()),
            message_id: Some("m1".into()),
            media_delivered: true,
            warnings: vec!["w".into()],
            ..OutboundSendResult::default()
        };
        let json = success.to_json();
        assert_eq!(json["success"], serde_json::json!(true));
        assert_eq!(json["media_delivered"], serde_json::json!(true));
        assert_eq!(json["warnings"], serde_json::json!(["w"]));

        let failure = OutboundSendResult {
            success: false,
            partial_success: true,
            media_dropped: vec!["x".into()],
            error: Some("Delivery incomplete".into()),
            ..OutboundSendResult::default()
        };
        let json = failure.to_json();
        assert_eq!(json["partial_success"], serde_json::json!(true));
        assert_eq!(json["media_dropped"], serde_json::json!(["x"]));
        assert!(json.get("success").is_none());
        assert_eq!(json["error"], serde_json::json!("Delivery incomplete"));
    }
}
