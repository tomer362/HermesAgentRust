//! Shared outbound send semantics modelled on upstream `gateway/outbound/` (`send.py`,
//! `senders.py`, `targets.py`) and `gateway/platforms/base.py` (`extract_media`).
//!
//! Target resolution, `MEDIA:` directive extraction, caption splitting and error sanitization
//! live here so the CLI `hermes send` command and the gateway delivery bridge share one
//! implementation.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::channel_directory::ChannelDirectory;
use crate::platform::{MessageType, PlatformCapabilities, PlatformConfig};
use crate::registry::{PlatformEntry, PlatformRegistry, StandaloneSendRequest};
use crate::settings::GatewaySettings;
use crate::target_syntax::TargetSyntax;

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
static MD_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\((https?://[^\s\)]+)\)").expect("md image"));
static HTML_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<img\s+src=["']?(https?://[^\s"'<>]+)["']?\s*/?>\s*(?:</img>)?"#)
        .expect("html image")
});
const IMAGE_URL_MARKERS: &[&str] = &[
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    "fal.media",
    "fal-cdn",
    "replicate.delivery",
];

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

fn looks_like_image_url(url: &str) -> bool {
    let lowered = url.to_ascii_lowercase();
    IMAGE_URL_MARKERS
        .iter()
        .any(|marker| lowered.ends_with(marker) || lowered.contains(marker))
}

/// Extract `![alt](https://...png)` and `<img src="...">` image URLs from a response, returning
/// `([(url, alt), ...], content with only the extracted tags removed)`. Non-image markdown links
/// and image tags carrying non-image URLs survive untouched (upstream
/// `BasePlatformAdapter.extract_images`).
pub fn extract_images(content: &str) -> (Vec<(String, String)>, String) {
    let mut images: Vec<(String, String)> = Vec::new();
    for captures in MD_IMAGE_RE.captures_iter(content) {
        let Some(url) = captures.get(2).map(|value| value.as_str()) else {
            continue;
        };
        if !looks_like_image_url(url) {
            continue;
        }
        let alt = captures
            .get(1)
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default();
        images.push((url.to_owned(), alt));
    }
    for captures in HTML_IMAGE_RE.captures_iter(content) {
        let Some(url) = captures.get(1).map(|value| value.as_str()) else {
            continue;
        };
        images.push((url.to_owned(), String::new()));
    }
    if images.is_empty() {
        return (images, content.to_owned());
    }
    let extracted_urls: HashSet<&str> = images.iter().map(|(url, _)| url.as_str()).collect();
    let cleaned = MD_IMAGE_RE.replace_all(content, |captures: &regex::Captures<'_>| {
        let url = captures.get(2).map_or("", |value| value.as_str());
        if extracted_urls.contains(url) {
            String::new()
        } else {
            captures
                .get(0)
                .map_or("", |value| value.as_str())
                .to_owned()
        }
    });
    let cleaned = HTML_IMAGE_RE.replace_all(&cleaned, |captures: &regex::Captures<'_>| {
        let url = captures.get(1).map_or("", |value| value.as_str());
        if extracted_urls.contains(url) {
            String::new()
        } else {
            captures
                .get(0)
                .map_or("", |value| value.as_str())
                .to_owned()
        }
    });
    let mut cleaned = cleaned.into_owned();
    while cleaned.contains("\n\n\n") {
        cleaned = cleaned.replace("\n\n\n", "\n\n");
    }
    (images, cleaned.trim().to_owned())
}

/// Human-readable mirror summary for a media-only send (upstream `_describe_media_for_mirror`).
pub fn describe_media_for_mirror(attachments: &[OutboundAttachment]) -> String {
    match attachments {
        [] => String::new(),
        [attachment] => {
            let ext = extension(&attachment.path);
            if attachment.is_voice && VOICE_EXTS.contains(&ext.as_str()) {
                return "[Sent voice message]".to_owned();
            }
            let kind = if IMAGE_EXTS.contains(&ext.as_str()) {
                "image"
            } else if VIDEO_EXTS.contains(&ext.as_str()) {
                "video"
            } else if AUDIO_EXTS.contains(&ext.as_str()) {
                "audio"
            } else {
                "document"
            };
            format!("[Sent {kind} attachment]")
        }
        many => format!("[Sent {} media attachments]", many.len()),
    }
}

/// Best-effort mirror of a successful outbound message into the target chat's gateway session
/// transcript (upstream `_mirror_sent_message`); returns whether the session was updated.
pub fn mirror_sent_message(
    profile_root: &Path,
    platform: &str,
    chat_id: &str,
    thread_id: Option<&str>,
    message: &str,
    source_label: &str,
    user_id: Option<&str>,
) -> bool {
    let _ = user_id;
    let extraction = extract_media(message);
    let cleaned = extraction.cleaned_text.trim();
    let mirror_text = if cleaned.is_empty() {
        describe_media_for_mirror(&extraction.attachments)
    } else {
        cleaned.to_owned()
    };
    if mirror_text.is_empty() {
        return false;
    }
    crate::webhook::mirror::mirror_to_session(
        profile_root,
        platform,
        chat_id,
        &mirror_text,
        source_label,
        thread_id,
        "assistant",
    )
}

/// Skip a redundant cron `send_message` when the scheduler will already auto-deliver the job's
/// final response to the same target (upstream `_maybe_skip_cron_duplicate_send`).
pub fn maybe_skip_cron_duplicate_send(
    env: &dyn Fn(&str) -> Option<String>,
    platform: &str,
    chat_id: &str,
    thread_id: Option<&str>,
) -> Option<OutboundSendResult> {
    let auto_platform = env("HERMES_CRON_AUTO_DELIVER_PLATFORM")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let auto_chat_id = env("HERMES_CRON_AUTO_DELIVER_CHAT_ID")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let auto_thread = env("HERMES_CRON_AUTO_DELIVER_THREAD_ID")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let auto_thread = (!auto_thread.is_empty()).then_some(auto_thread);
    let target_thread = thread_id.map(str::trim).filter(|thread| !thread.is_empty());
    if auto_platform.is_empty()
        || auto_chat_id.is_empty()
        || auto_platform != platform.trim().to_ascii_lowercase()
        || auto_chat_id != chat_id.trim()
        || auto_thread.as_deref() != target_thread
    {
        return None;
    }
    let target_label = match target_thread {
        Some(thread) => format!("{}:{}:{thread}", platform.trim(), chat_id.trim()),
        None => format!("{}:{}", platform.trim(), chat_id.trim()),
    };
    Some(OutboundSendResult {
        success: true,
        platform: Some(platform.trim().to_ascii_lowercase()),
        chat_id: Some(chat_id.trim().to_owned()),
        skipped: Some(true),
        reason: Some("cron_auto_delivery_duplicate_target".to_owned()),
        target: Some(target_label.clone()),
        note: Some(format!(
            "Skipped send_message to {target_label}. This cron job will already auto-deliver its \
             final response to that same target. Put the intended user-facing content in your \
             final response instead, or use a different target if you want an additional message."
        )),
        ..OutboundSendResult::default()
    })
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

fn legacy_parse_explicit_target(
    platform: &str,
    target_ref: &str,
) -> (Option<String>, Option<String>, bool) {
    let trimmed = target_ref.trim();
    if trimmed.is_empty() {
        return (None, None, false);
    }
    if trimmed.starts_with("user:") || trimmed.starts_with("user_name:") {
        return (Some(trimmed.to_owned()), None, true);
    }
    if platform == "matrix" {
        let (chat_id, thread_id) = match trimmed.rfind(":$") {
            Some(index) if index > 0 => (
                trimmed[..index].to_owned(),
                Some(trimmed[index + 1..].to_owned()),
            ),
            _ => (trimmed.to_owned(), None),
        };
        let explicit = chat_id.starts_with('!') || chat_id.starts_with('@');
        return (
            explicit.then_some(chat_id),
            if explicit { thread_id } else { None },
            explicit,
        );
    }
    if PHONE_PLATFORMS.contains(&platform) && E164_RE.is_match(trimmed) {
        return (Some(trimmed.to_owned()), None, true);
    }
    if matches!(platform, "signal" | "teams" | "simplex" | "email") {
        let explicit = match platform {
            "signal" => trimmed.starts_with("group:") || trimmed.starts_with('+'),
            "teams" => {
                trimmed.starts_with("19:")
                    || trimmed.contains("@thread")
                    || trimmed.starts_with("a:")
                    || trimmed.starts_with("8:")
            }
            "simplex" => {
                trimmed.starts_with("group:")
                    || (!trimmed.is_empty() && trimmed.chars().all(|ch| ch.is_ascii_digit()))
            }
            "email" => trimmed.contains('@') && trimmed.rsplit_once('.').is_some(),
            _ => false,
        };
        return (explicit.then(|| trimmed.to_owned()), None, explicit);
    }
    let digits = trimmed.trim_start_matches('-');
    let numeric = !digits.is_empty()
        && digits.chars().all(|ch| ch.is_ascii_digit())
        && trimmed.chars().filter(|ch| *ch == '-').count() <= 1;
    let explicit = numeric || (platform == "xmpp" && trimmed.contains('@'));
    if explicit {
        (Some(trimmed.to_owned()), None, true)
    } else {
        (None, None, false)
    }
}

fn validate_target(
    entry: Option<&PlatformEntry>,
    platform: &str,
    target_ref: &str,
    chat_id: String,
    thread_id: Option<String>,
) -> Result<(String, Option<String>), String> {
    let Some(validator) = entry.and_then(PlatformEntry::target_validator) else {
        return Ok((chat_id, thread_id));
    };
    let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| validator(&chat_id)));
    match verdict {
        Err(_) => Err(format!("Target validator failed for platform '{platform}'")),
        Ok(Ok(())) => Ok((chat_id, thread_id)),
        Ok(Err(detail)) => {
            let detail = detail.trim();
            if detail.is_empty() {
                Err(format!("Invalid target '{target_ref}' on {platform}"))
            } else {
                Err(format!(
                    "Invalid target '{target_ref}' on {platform}: {detail}"
                ))
            }
        }
    }
}

enum ParserClaim {
    Claimed(Result<(String, Option<String>), String>),
    NotExplicit,
    Unrecognized,
}

fn claim_with_parser(entry: &PlatformEntry, platform: &str, target_ref: &str) -> ParserClaim {
    let Some(parser) = entry.target_parser() else {
        return ParserClaim::Unrecognized;
    };
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser(target_ref)));
    match parsed {
        Err(_) | Ok(Err(_)) => ParserClaim::Claimed(Err(format!(
            "Target parser failed for platform '{platform}'"
        ))),
        Ok(Ok(TargetSyntax::Explicit { chat_id, thread_id })) => {
            if chat_id.trim().is_empty() {
                return ParserClaim::Claimed(Err(format!(
                    "Target parser for platform '{platform}' returned an invalid result"
                )));
            }
            ParserClaim::Claimed(validate_target(
                Some(entry),
                platform,
                target_ref,
                chat_id,
                thread_id,
            ))
        }
        Ok(Ok(TargetSyntax::NotExplicit)) => ParserClaim::NotExplicit,
        Ok(Ok(TargetSyntax::Unrecognized)) => ParserClaim::Unrecognized,
    }
}

fn parse_directory_result(
    platform: &str,
    resolved: &str,
    entry: Option<&PlatformEntry>,
) -> (String, Option<String>) {
    if let Some(entry) = entry
        && let ParserClaim::Claimed(Ok((chat_id, thread_id))) =
            claim_with_parser(entry, platform, resolved)
    {
        return (chat_id, thread_id);
    }
    let (chat_id, thread_id, explicit) = legacy_parse_explicit_target(platform, resolved);
    match (explicit, chat_id) {
        (true, Some(chat_id)) => (chat_id, thread_id),
        _ => (resolved.trim().to_owned(), None),
    }
}

/// Resolve one send target the same way for every caller (CLI, cron, future model tool):
/// plugin-declared parsers are the authority on native syntax, then generic explicit rules
/// (E.164 phone numbers, numeric ids, Matrix `!`/`@`, XMPP JIDs), then channel-directory name
/// resolution; validators have the final say. `pass_unresolved_references` hands unresolved targets
/// on built-in/parser-less plugin platforms to the adapter unchanged (cron fallback).
pub fn resolve_send_target(
    platform_name: &str,
    target_ref: &str,
    registry: &PlatformRegistry,
    directory: Option<&ChannelDirectory>,
    pass_unresolved_references: bool,
) -> Result<(String, Option<String>), String> {
    let platform = platform_name.trim().to_ascii_lowercase();
    let target_ref = target_ref.trim();
    let entry = registry.get(&platform);
    let mut skip_generic = false;
    if let Some(entry) = entry {
        match claim_with_parser(entry, &platform, target_ref) {
            ParserClaim::Claimed(result) => return result,
            ParserClaim::NotExplicit => skip_generic = true,
            ParserClaim::Unrecognized => {}
        }
    }
    if !skip_generic {
        let (chat_id, thread_id, explicit) = legacy_parse_explicit_target(&platform, target_ref);
        if explicit && let Some(chat_id) = chat_id {
            return validate_target(entry, &platform, target_ref, chat_id, thread_id);
        }
    }
    if let Some(resolved) =
        directory.and_then(|directory| directory.resolve_channel_name(&platform, target_ref))
    {
        let (chat_id, thread_id) = parse_directory_result(&platform, &resolved, entry);
        return validate_target(entry, &platform, target_ref, chat_id, thread_id);
    }
    let Some(entry) = entry else {
        return Err(unknown_platform_error(&platform));
    };
    let is_plugin = entry.is_plugin();
    if pass_unresolved_references && !(is_plugin && entry.target_parser().is_some()) {
        return validate_target(
            Some(entry),
            &platform,
            target_ref,
            target_ref.to_owned(),
            None,
        );
    }
    let hint = if is_plugin {
        "The plugin parser did not recognize it and no channel-directory entry matched."
    } else {
        "Run `hermes send --list` to see available targets."
    };
    Err(format!(
        "Could not resolve '{target_ref}' on {platform}. {hint}"
    ))
}

/// New-send target resolution: home channels plus directory-aware explicit/plugin resolution.
pub fn resolve_target_for_send(
    raw: &str,
    settings: &GatewaySettings,
    env: &dyn Fn(&str) -> Option<String>,
    registry: &PlatformRegistry,
    directory: Option<&ChannelDirectory>,
    pass_unresolved_references: bool,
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
        let (chat_id, thread_id) = resolve_send_target(
            &platform,
            target_ref,
            registry,
            directory,
            pass_unresolved_references,
        )?;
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

/// One-shot send through a plugin platform's registered standalone sender (`standalone_sender_fn`).
pub async fn send_via_standalone(
    entry: &PlatformEntry,
    config: &PlatformConfig,
    profile_root: Option<&Path>,
    target: &ResolvedTarget,
    message: &str,
    options: &OutboundOptions,
) -> OutboundSendResult {
    let platform_name = target.platform.trim().to_ascii_lowercase();
    let chat_id = target.chat_id.trim();
    let mut result = OutboundSendResult {
        platform: Some(platform_name.clone()),
        chat_id: Some(chat_id.to_owned()),
        ..OutboundSendResult::default()
    };
    if platform_name.is_empty() || chat_id.is_empty() {
        result.error = Some("target requires a platform and chat id".to_owned());
        return result;
    }
    let Some(sender) = entry.standalone_sender() else {
        result.error = Some(format!(
            "{} plugin not registered or missing standalone_sender_fn",
            entry.label
        ));
        return result;
    };
    let mentions = match normalize_mentions(&platform_name, &options.mentions) {
        Ok(mentions) => mentions,
        Err(error) => {
            result.error = Some(sanitize_error_text(&error));
            return result;
        }
    };
    let extraction = extract_media(message);
    result.media_dropped = extraction.dropped.clone();
    if extraction.cleaned_text.trim().is_empty() && extraction.attachments.is_empty() {
        result.error =
            Some("No deliverable text or media remained after processing MEDIA tags".to_owned());
        return result;
    }
    let request = StandaloneSendRequest {
        config: config.clone(),
        profile_root: profile_root.map(Path::to_path_buf),
        chat_id: chat_id.to_owned(),
        thread_id: target.thread_id.clone(),
        message: extraction.cleaned_text,
        media: extraction
            .attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.path.clone(),
                    attachment.is_voice,
                    options.force_document || attachment.as_document,
                )
            })
            .collect(),
        mentions,
        notify: options.notify,
        job_id: options.job_id.clone(),
    };
    let sent = sender.send(&request).await;
    if !sent.success {
        let detail = bounded_send_error(sent.error.as_deref().unwrap_or("unknown error"));
        result.error = Some(sanitize_error_text(&format!(
            "Plugin standalone send failed: {detail}"
        )));
        return result;
    }
    if !result.media_dropped.is_empty() {
        result.success = false;
        result.partial_success = true;
        result.error = Some(format!(
            "Delivery incomplete: {} requested MEDIA attachment(s) dropped before delivery \
             (see media_dropped)",
            result.media_dropped.len()
        ));
        return result;
    }
    result.success = true;
    result.message_id = sent.message_id;
    result.media_delivered = !request.media.is_empty();
    if target.used_home_channel {
        result.note = Some(format!(
            "Sent to {platform_name} home channel (chat_id: {chat_id})"
        ));
    }
    result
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
    pub skipped: Option<bool>,
    pub reason: Option<String>,
    pub target: Option<String>,
    pub mirrored: bool,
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
        if self.mirrored {
            map.insert("mirrored".to_owned(), Value::Bool(true));
        }
        if let Some(filtered) = &self.filtered {
            map.insert("filtered".to_owned(), Value::String(filtered.clone()));
        }
        if self.skipped == Some(true) {
            map.insert("skipped".to_owned(), Value::Bool(true));
        }
        if let Some(reason) = &self.reason {
            map.insert("reason".to_owned(), Value::String(reason.clone()));
        }
        if let Some(target) = &self.target {
            map.insert("target".to_owned(), Value::String(target.clone()));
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

    #[test]
    fn extract_images_matches_upstream_shapes() {
        let (images, cleaned) = extract_images("Just regular text.");
        assert!(images.is_empty());
        assert_eq!(cleaned, "Just regular text.");

        let (images, cleaned) =
            extract_images("Here is a photo: ![cat](https://example.com/cat.png)");
        assert_eq!(
            images,
            vec![("https://example.com/cat.png".to_owned(), "cat".to_owned())]
        );
        assert!(!cleaned.contains("![cat]"));

        let (images, _) = extract_images("![gen](https://fal.media/files/abc123/output.png)");
        assert_eq!(
            images,
            vec![(
                "https://fal.media/files/abc123/output.png".to_owned(),
                "gen".to_owned()
            )]
        );
        let (images, _) = extract_images("![](https://replicate.delivery/pbxt/abc/output)");
        assert_eq!(
            images,
            vec![(
                "https://replicate.delivery/pbxt/abc/output".to_owned(),
                String::new()
            )]
        );
        let (images, cleaned) =
            extract_images("Check this: <img src=\"https://example.com/photo.png\">");
        assert_eq!(
            images,
            vec![("https://example.com/photo.png".to_owned(), String::new())]
        );
        assert!(!cleaned.contains("<img"));

        let content = "Here is the image: ![photo](https://fal.media/cat.png)\n\
                       And a doc: ![report](https://example.com/report.pdf)";
        let (images, cleaned) = extract_images(content);
        assert_eq!(
            images,
            vec![("https://fal.media/cat.png".to_owned(), "photo".to_owned())]
        );
        assert!(cleaned.contains("![report](https://example.com/report.pdf)"));
        assert!(!cleaned.contains("![photo]"));
    }

    #[test]
    fn media_mirror_descriptions_and_summaries() {
        let image = OutboundAttachment {
            path: PathBuf::from("/tmp/a.png"),
            is_voice: false,
            as_document: false,
        };
        let voice = OutboundAttachment {
            path: PathBuf::from("/tmp/a.ogg"),
            is_voice: true,
            as_document: false,
        };
        assert_eq!(describe_media_for_mirror(&[]), "");
        assert_eq!(
            describe_media_for_mirror(std::slice::from_ref(&image)),
            "[Sent image attachment]"
        );
        assert_eq!(
            describe_media_for_mirror(std::slice::from_ref(&voice)),
            "[Sent voice message]"
        );
        assert_eq!(
            describe_media_for_mirror(&[image.clone(), image]),
            "[Sent 2 media attachments]"
        );
    }

    #[test]
    fn mirror_sent_message_appends_to_target_session_and_handles_media_only() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let seed = hermes_sqlite::NewSession {
            id: Some("dm-send".into()),
            source: "telegram".into(),
            ..Default::default()
        };
        hermes_sqlite::create_session_api(root, seed).unwrap();
        hermes_sqlite::record_gateway_session_identity(
            root,
            "dm-send",
            &hermes_sqlite::GatewaySessionIdentity {
                session_key: "agent:main:telegram:dm:42".into(),
                platform: "telegram".into(),
                chat_id: "42".into(),
                chat_type: "dm".into(),
                thread_id: None,
                user_id: Some("42".into()),
                profile: None,
            },
        )
        .unwrap();
        assert!(mirror_sent_message(
            root,
            "telegram",
            "42",
            None,
            "hello from cli",
            "cli",
            None
        ));
        let rows = hermes_sqlite::session_mirror_messages(root, "dm-send");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["role"], "assistant");
        assert_eq!(rows[0]["content"], "hello from cli");

        let image = directory.path().join("shot.png");
        std::fs::write(&image, b"png").unwrap();
        let media_message = format!("MEDIA:{}", image.display());
        assert!(mirror_sent_message(
            root,
            "telegram",
            "42",
            None,
            &media_message,
            "cli",
            None
        ));
        let rows = hermes_sqlite::session_mirror_messages(root, "dm-send");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["content"], "[Sent image attachment]");
        assert!(!mirror_sent_message(
            root,
            "telegram",
            "missing-chat",
            None,
            "x",
            "cli",
            None
        ));
        assert!(!mirror_sent_message(
            root, "telegram", "42", None, "", "cli", None
        ));
    }

    #[test]
    fn cron_duplicate_send_skip_matches_target_and_thread() {
        let env = |name: &str| match name {
            "HERMES_CRON_AUTO_DELIVER_PLATFORM" => Some("Telegram".to_owned()),
            "HERMES_CRON_AUTO_DELIVER_CHAT_ID" => Some("42".to_owned()),
            "HERMES_CRON_AUTO_DELIVER_THREAD_ID" => Some("7".to_owned()),
            _ => None,
        };
        assert!(maybe_skip_cron_duplicate_send(&env, "telegram", "42", None).is_none());
        assert!(maybe_skip_cron_duplicate_send(&env, "telegram", "42", Some("8")).is_none());
        assert!(maybe_skip_cron_duplicate_send(&env, "discord", "42", Some("7")).is_none());
        let skipped = maybe_skip_cron_duplicate_send(&env, "Telegram", "42", Some("7")).unwrap();
        let json = skipped.to_json();
        assert_eq!(json["success"], serde_json::json!(true));
        assert_eq!(json["skipped"], serde_json::json!(true));
        assert_eq!(
            json["reason"],
            serde_json::json!("cron_auto_delivery_duplicate_target")
        );
        assert_eq!(json["target"], serde_json::json!("Telegram:42:7"));
        assert!(
            json["note"]
                .as_str()
                .unwrap()
                .contains("already auto-deliver")
        );
        let no_thread_env = |name: &str| match name {
            "HERMES_CRON_AUTO_DELIVER_PLATFORM" => Some("telegram".to_owned()),
            "HERMES_CRON_AUTO_DELIVER_CHAT_ID" => Some("42".to_owned()),
            _ => None,
        };
        let skipped =
            maybe_skip_cron_duplicate_send(&no_thread_env, "telegram", "42", None).unwrap();
        assert_eq!(
            skipped.to_json()["target"],
            serde_json::json!("telegram:42")
        );
    }

    fn custom_registry(entries: Vec<PlatformEntry>) -> PlatformRegistry {
        let mut registry = PlatformRegistry::new();
        for entry in entries {
            registry.register(entry);
        }
        registry
    }

    fn fake_entry(name: &str, source: crate::registry::PlatformSource) -> PlatformEntry {
        PlatformEntry::new(name, "Fixture", source, &[], |_| None)
    }

    #[test]
    fn plugin_parser_and_validator_are_authoritative() {
        let name = "fmsg-ext";
        let registry = custom_registry(vec![
            fake_entry(name, crate::registry::PlatformSource::Plugin)
                .with_target_parser_fn(|reference| {
                    let normalized = reference.trim().to_ascii_lowercase();
                    if normalized.starts_with('@') && normalized[1..].contains('@') {
                        Ok(TargetSyntax::Explicit {
                            chat_id: normalized,
                            thread_id: None,
                        })
                    } else {
                        Ok(TargetSyntax::Unrecognized)
                    }
                })
                .with_target_validator_fn(|chat_id| {
                    if chat_id.ends_with("@blocked.example") {
                        Err("recipient is outside the allowlist".to_owned())
                    } else {
                        Ok(())
                    }
                }),
        ]);
        assert_eq!(
            resolve_send_target(name, "  @Alice@Example.COM  ", &registry, None, false),
            Ok(("@alice@example.com".to_owned(), None))
        );
        let error = resolve_send_target(name, "@alice@blocked.example", &registry, None, false)
            .unwrap_err();
        assert_eq!(
            error,
            "Invalid target '@alice@blocked.example' on fmsg-ext: recipient is outside the allowlist"
        );
        let error = resolve_send_target(name, "dm:opaque", &registry, None, false).unwrap_err();
        assert!(
            error.contains("plugin parser did not recognize it"),
            "{error}"
        );
        assert!(resolve_send_target(name, "dm:opaque", &registry, None, true).is_err());

        let failing = custom_registry(vec![
            fake_entry("fmsg-fail", crate::registry::PlatformSource::Plugin)
                .with_target_parser_fn(|_| Err("credential-shaped detail".to_owned())),
        ]);
        assert_eq!(
            resolve_send_target("fmsg-fail", "recipient", &failing, None, false),
            Err("Target parser failed for platform 'fmsg-fail'".to_owned())
        );
        let invalid_shape = custom_registry(vec![
            fake_entry("fmsg-invalid", crate::registry::PlatformSource::Plugin)
                .with_target_parser_fn(|_| {
                    Ok(TargetSyntax::Explicit {
                        chat_id: String::new(),
                        thread_id: None,
                    })
                }),
        ]);
        assert_eq!(
            resolve_send_target("fmsg-invalid", "recipient", &invalid_shape, None, false),
            Err("Target parser for platform 'fmsg-invalid' returned an invalid result".to_owned())
        );
        let panicking = custom_registry(vec![
            fake_entry("fmsg-panic", crate::registry::PlatformSource::Plugin)
                .with_target_parser_fn(|_| panic!("plugin bug")),
        ]);
        assert_eq!(
            resolve_send_target("fmsg-panic", "recipient", &panicking, None, false),
            Err("Target parser failed for platform 'fmsg-panic'".to_owned())
        );
    }

    #[test]
    fn parserless_plugin_and_builtin_pass_through_only_when_requested() {
        let registry = custom_registry(vec![fake_entry(
            "fmsg-plain",
            crate::registry::PlatformSource::Plugin,
        )]);
        assert!(
            resolve_send_target("fmsg-plain", "dm:panyaozhen", &registry, None, false)
                .unwrap_err()
                .contains("Could not resolve")
        );
        assert_eq!(
            resolve_send_target("fmsg-plain", "dm:panyaozhen", &registry, None, true),
            Ok(("dm:panyaozhen".to_owned(), None))
        );
        let builtin = PlatformRegistry::with_builtin();
        assert_eq!(
            resolve_send_target("telegram", "ops-room", &builtin, None, true),
            Ok(("ops-room".to_owned(), None))
        );
        assert!(
            resolve_send_target("telegram", "ops-room", &builtin, None, false)
                .unwrap_err()
                .contains("Run `hermes send --list`")
        );
    }

    #[test]
    fn builtin_parsers_and_directory_resolution_cover_send_shapes() {
        let registry = PlatformRegistry::with_builtin();
        assert_eq!(
            resolve_send_target("telegram", "-100123:55", &registry, None, false),
            Ok(("-100123".to_owned(), Some("55".to_owned())))
        );
        assert_eq!(
            resolve_send_target("telegram", "@my_channel", &registry, None, false),
            Ok(("@my_channel".to_owned(), None))
        );
        assert!(resolve_send_target("telegram", "-100123:Debug", &registry, None, false).is_err());
        assert_eq!(
            resolve_send_target("slack", "@ann", &registry, None, false),
            Ok(("user_name:ann".to_owned(), None))
        );
        assert_eq!(
            resolve_send_target("slack", "C0123ABCDE:111.222", &registry, None, false),
            Ok(("C0123ABCDE".to_owned(), Some("111.222".to_owned())))
        );
        assert_eq!(
            resolve_send_target("matrix", "!room:example.org:$evt", &registry, None, false),
            Ok(("!room:example.org".to_owned(), Some("$evt".to_owned())))
        );
        assert_eq!(
            resolve_send_target("email", " Alice@Example.com ", &registry, None, false),
            Ok(("Alice@Example.com".to_owned(), None))
        );
        assert_eq!(
            resolve_send_target("signal", "group: abc ", &registry, None, false),
            Ok(("group:abc".to_owned(), None))
        );
        assert_eq!(
            resolve_send_target("sms", "+15551234567", &registry, None, false),
            Ok(("+15551234567".to_owned(), None))
        );

        let mut directory = ChannelDirectory::default();
        directory.platforms.insert(
            "discord".to_owned(),
            vec![crate::channel_directory::ChannelEntry::new(
                "111", "bot-home", "channel",
            )],
        );
        assert_eq!(
            resolve_send_target("discord", "#bot-home", &registry, Some(&directory), false),
            Ok(("111".to_owned(), None))
        );
        let error = resolve_send_target(
            "discord",
            "missing-room",
            &registry,
            Some(&directory),
            false,
        )
        .unwrap_err();
        assert!(error.contains("missing-room") && error.contains("Could not resolve"));
    }

    struct FakeSender {
        calls: std::sync::Mutex<Vec<StandaloneSendRequest>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl crate::registry::StandaloneSender for FakeSender {
        async fn send(&self, request: &StandaloneSendRequest) -> crate::platform::SendResult {
            self.calls.lock().unwrap().push(request.clone());
            if self.fail {
                crate::platform::SendResult::failed(
                    "transport down",
                    crate::platform::SendErrorKind::Transient,
                )
            } else {
                crate::platform::SendResult::ok(Some("msg-7".into()))
            }
        }
    }

    #[tokio::test]
    async fn standalone_sender_seam_passes_request_and_maps_outcomes() {
        let sender = std::sync::Arc::new(FakeSender {
            calls: std::sync::Mutex::default(),
            fail: false,
        });
        let entry = fake_entry("fmsg-send", crate::registry::PlatformSource::Plugin)
            .with_standalone_sender(sender.clone());
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("shot.png");
        std::fs::write(&image, b"png").unwrap();
        let config = PlatformConfig {
            enabled: true,
            ..PlatformConfig::default()
        };
        let target = ResolvedTarget {
            platform: "fmsg-send".to_owned(),
            chat_id: "room-1".to_owned(),
            thread_id: Some("th".to_owned()),
            used_home_channel: false,
        };
        let result = send_via_standalone(
            &entry,
            &config,
            Some(directory.path()),
            &target,
            &format!("caption MEDIA:{}", image.display()),
            &OutboundOptions {
                job_id: Some("job-1".into()),
                notify: Some(false),
                ..OutboundOptions::default()
            },
        )
        .await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("msg-7"));
        assert!(result.media_delivered);
        {
            let calls = sender.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].chat_id, "room-1");
            assert_eq!(calls[0].thread_id.as_deref(), Some("th"));
            assert_eq!(calls[0].message, "caption");
            assert_eq!(calls[0].media.len(), 1);
            assert_eq!(calls[0].profile_root.as_deref(), Some(directory.path()));
            assert_eq!(calls[0].job_id.as_deref(), Some("job-1"));
            assert_eq!(calls[0].notify, Some(false));
        }

        let failing = fake_entry("fmsg-fail-send", crate::registry::PlatformSource::Plugin)
            .with_standalone_sender(std::sync::Arc::new(FakeSender {
                calls: std::sync::Mutex::default(),
                fail: true,
            }));
        let result = send_via_standalone(
            &failing,
            &config,
            None,
            &target,
            "hello",
            &OutboundOptions::default(),
        )
        .await;
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("transport down"));
    }
}
