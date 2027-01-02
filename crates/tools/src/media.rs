//! Shared media source resolution and file-policy helpers for the media/speech tools.
//!
//! Mirrors the bounded parts of upstream `tools/image_source.py`, `tools/vision_tools.py`,
//! `agent/file_safety.py` and `tools/tts_tool.py`: `data:`, `http(s):`, `file://` and local
//! paths resolve through one size/MIME/credential-guard chokepoint so every tool applies the
//! same media policy. Loopback/provider endpoints are injectable through profile config and
//! environment variables so tests exercise the tools against local fake servers.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::credentials::ProfileEnv;
use hermes_config::media::{MediaConfig, allow_private_urls};
use serde_json::{Value, json};

use crate::profile_config;
use crate::redact;

pub const MAX_INGEST_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_HOST_IMAGE_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ERROR_CHARS: usize = 2048;
pub const MAX_INLINE_SOURCE_CHARS: usize = 3_500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
}

impl MediaKind {
    pub fn permitted(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedMedia {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub origin: &'static str,
}

/// Injectable sleep seam for media download retry backoff (deterministic tests use a recorder).
#[async_trait]
pub trait MediaSleeper: Send + Sync {
    async fn sleep(&self, duration: Duration);
}

pub struct TokioSleeper;

#[async_trait]
impl MediaSleeper for TokioSleeper {
    async fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            tokio::time::sleep(duration).await;
        }
    }
}

/// Retry policy for media downloads, mirroring upstream `_download_media`: image downloads retry
/// only transient failures (429/5xx/transport), video downloads retry every non-fatal failure.
#[derive(Clone, Copy, Debug)]
pub struct DownloadPolicy {
    pub attempts: usize,
    pub retry_all: bool,
    pub base_delay: Duration,
}

impl DownloadPolicy {
    pub const NONE: Self = Self {
        attempts: 1,
        retry_all: false,
        base_delay: Duration::ZERO,
    };
    pub const IMAGE: Self = Self {
        attempts: 3,
        retry_all: false,
        base_delay: Duration::from_secs(2),
    };
    pub const VIDEO: Self = Self {
        attempts: 3,
        retry_all: true,
        base_delay: Duration::from_secs(2),
    };

    pub fn for_kind(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Image => Self::IMAGE,
            MediaKind::Video => Self::VIDEO,
            MediaKind::Audio => Self::IMAGE,
        }
    }
}

/// Read the profile's config.yaml source (empty when absent).
pub fn config_source(profile: &Path) -> String {
    profile_config::read_config(profile).unwrap_or_default()
}

/// Parsed media/speech config sections for `profile`.
pub fn media_config(profile: &Path) -> MediaConfig {
    let source = config_source(profile);
    MediaConfig::parse(&source).unwrap_or_default()
}

/// Resolve an environment variable through the profile's .env layers, then the process env.
pub fn profile_env(profile: &Path, name: &str) -> Option<String> {
    let env = ProfileEnv::load(profile);
    env.resolve(name, |key| std::env::var(key).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Resolve a secret from config first, then a named env var, then fallback env vars.
pub fn resolve_secret(
    profile: &Path,
    configured: &str,
    key_env: &str,
    env_names: &[&str],
) -> Option<String> {
    if !configured.trim().is_empty() {
        return Some(configured.trim().to_owned());
    }
    if !key_env.trim().is_empty()
        && let Some(value) = profile_env(profile, key_env.trim())
    {
        return Some(value);
    }
    env_names.iter().find_map(|name| profile_env(profile, name))
}

/// `HERMES_ALLOW_PRIVATE_URLS` > `security.allow_private_urls`, as the web tool resolves it.
pub fn allow_private(profile: &Path) -> bool {
    let source = config_source(profile);
    let configured = allow_private_urls(&source).ok().flatten().unwrap_or(false);
    match profile_env(profile, "HERMES_ALLOW_PRIVATE_URLS")
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("true" | "1" | "yes") => true,
        Some("false" | "0" | "no") => false,
        _ => configured,
    }
}

/// Keep an error destined for model context short and free of credential-looking text.
pub fn bounded_redacted(message: &str) -> String {
    let redacted = redact::redact_sensitive_text(message, false);
    if redacted.chars().count() <= MAX_ERROR_CHARS {
        return redacted;
    }
    let head: String = redacted.chars().take(MAX_ERROR_CHARS).collect();
    format!("{head}… [truncated]")
}

/// `tool_error(message, **extra)`-style JSON string with a redacted, bounded message.
pub fn tool_error(message: &str, success: Option<bool>) -> String {
    let mut value = json!({"error": bounded_redacted(message)});
    if let Some(success) = success {
        value["success"] = json!(success);
    }
    value.to_string()
}

pub fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact::redact_sensitive_text(text, false),
        Value::Array(items) => items.iter_mut().for_each(redact_value),
        Value::Object(map) => map.values_mut().for_each(redact_value),
        _ => {}
    }
}

pub fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned())
}

/// Map common image extensions to a MIME type, as `_determine_mime_type` does.
pub fn image_mime_for_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");
    match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => "image/jpeg",
    }
}

fn source_path_component(path: &str) -> &str {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.split(['?', '#']).next().unwrap_or(path)
    } else {
        path
    }
}

/// Video extension -> MIME, mirroring `_VIDEO_MIME_TYPES`.
pub fn video_mime_for_path(path: &str) -> Option<&'static str> {
    let path = source_path_component(path);
    let lower = path.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");
    Some(match extension {
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/mov",
        "avi" => "video/mp4",
        "mkv" => "video/mp4",
        "mpeg" | "mpg" => "video/mpeg",
        _ => return None,
    })
}

pub fn unsupported_video_format(path: &str) -> String {
    let path = source_path_component(path);
    let extension = path
        .rsplit('.')
        .next()
        .filter(|_| path.contains('.'))
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default();
    format!(
        "Unsupported video format: '{extension}'. Supported: .avi, .mkv, .mov, .mp4, .mpeg, .mpg, .webm"
    )
}

/// Sniff common raster image magic bytes. Returns `None` for non-images or corrupt headers.
/// ISO-BMFF still-image brands (`ftyp` at 4..8, major brand 8..12, compatible brands every 4
/// bytes from 16). The brand scan is bounded by the declared ftyp box size; AV1 brands win over
/// generic HEIF (`mif1`) so AVIF files with a generic major brand still classify correctly.
pub fn sniff_ftyp_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if size < 16 || bytes.len() < size {
        return None;
    }
    let limit = size.min(bytes.len());
    let mut brands: Vec<&[u8]> = Vec::with_capacity(1 + limit.saturating_sub(16) / 4);
    brands.push(&bytes[8..12]);
    let mut offset = 16;
    while offset + 4 <= limit {
        brands.push(&bytes[offset..offset + 4]);
        offset += 4;
    }
    if brands
        .iter()
        .any(|brand| matches!(*brand, b"avif" | b"avis" | b"av01"))
    {
        return Some("image/avif");
    }
    if brands.iter().any(|brand| {
        matches!(
            *brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"heim" | b"heis"
        )
    }) {
        return Some("image/heic");
    }
    None
}

pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if let Some(mime) = sniff_ftyp_image_mime(bytes) {
        return Some(mime);
    }
    if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        return Some("image/tiff");
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return Some("image/x-icon");
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let trimmed = head.trim_start();
    if (trimmed.starts_with("<svg") || trimmed.starts_with("<?xml"))
        && head.to_ascii_lowercase().contains("<svg")
    {
        return Some("image/svg+xml");
    }
    None
}

const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
const MAX_TIFF_ENTRIES: usize = 4096;

/// Validate an SVG payload as a safe, bounded vector image before embedding or transcoding.
pub fn validate_svg(data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Err("SVG image is empty".to_owned());
    }
    if data.len() > MAX_SVG_BYTES {
        return Err(format!(
            "SVG image exceeds the {MAX_SVG_BYTES} byte validation limit"
        ));
    }
    if data.contains(&0) {
        return Err("SVG image contains NUL bytes".to_owned());
    }
    let text = std::str::from_utf8(data).map_err(|_| "SVG image is not valid UTF-8".to_owned())?;
    let text = text.trim_start_matches('\u{feff}').trim();
    let lowered = text.to_ascii_lowercase();
    let has_root =
        lowered.starts_with("<svg") || (lowered.starts_with("<?xml") && lowered.contains("<svg"));
    if !has_root {
        return Err("SVG image has no <svg> root element".to_owned());
    }
    if !lowered.contains("</svg>") && !lowered.ends_with("/>") {
        return Err("SVG image is not closed".to_owned());
    }
    static UNSAFE: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        vec![
            (
                Regex::new(r"(?i)<!doctype|<!entity").expect("doctype regex"),
                "DOCTYPE/ENTITY declarations are not allowed in SVG",
            ),
            (
                Regex::new(r"(?i)<script\b|</script").expect("script regex"),
                "script elements are not allowed in SVG",
            ),
            (
                Regex::new(r"(?i)<foreignobject\b").expect("foreignObject regex"),
                "foreignObject elements are not allowed in SVG",
            ),
            (
                Regex::new(r"(?i)\bon[a-z]+\s*=").expect("event handler regex"),
                "event handler attributes are not allowed in SVG",
            ),
            (
                Regex::new(r"(?i)javascript\s*:|vbscript\s*:|data\s*:\s*text/html")
                    .expect("script uri regex"),
                "script URLs are not allowed in SVG",
            ),
            (
                Regex::new(r#"(?i)(?:xlink:)?href\s*=\s*["']\s*(?:https?:|file:|//)"#)
                    .expect("external href regex"),
                "external references are not allowed in SVG",
            ),
            (
                Regex::new(
                    r#"(?i)@import\b|expression\s*\(|url\s*\(\s*['\"]?\s*(?:https?:|file:|//)"#,
                )
                .expect("external css regex"),
                "external stylesheet references are not allowed in SVG",
            ),
        ]
    });
    for (pattern, message) in UNSAFE.iter() {
        if pattern.is_match(text) {
            return Err((*message).to_owned());
        }
    }
    Ok(())
}

/// Validate the baseline TIFF IFD layout so malformed/truncated files fail before decoding.
pub fn validate_tiff(data: &[u8]) -> Result<(), String> {
    if data.len() < 8 {
        return Err("TIFF image is too short".to_owned());
    }
    let little = match &data[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err("TIFF image has an invalid byte-order marker".to_owned()),
    };
    let u16_at = |offset: usize| -> Option<u16> {
        let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let u32_at = |offset: usize| -> Option<u32> {
        let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
        Some(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    if u16_at(2) != Some(42) {
        return Err("TIFF image has an invalid magic number".to_owned());
    }
    let offset = u32_at(4).ok_or_else(|| "TIFF image is truncated".to_owned())? as usize;
    if offset < 8 || offset + 2 > data.len() {
        return Err("TIFF first IFD offset is out of bounds".to_owned());
    }
    let count = u16_at(offset).unwrap_or(0) as usize;
    if count == 0 || count > MAX_TIFF_ENTRIES {
        return Err("TIFF IFD entry count is invalid".to_owned());
    }
    let end = offset
        .checked_add(2)
        .and_then(|value| value.checked_add(count.checked_mul(12)?))
        .and_then(|value| value.checked_add(4))
        .ok_or_else(|| "TIFF IFD layout overflows".to_owned())?;
    if end > data.len() {
        return Err("TIFF IFD entries are truncated".to_owned());
    }
    let mut tags = std::collections::HashSet::new();
    for index in 0..count {
        let entry = offset + 2 + index * 12;
        if let Some(tag) = u16_at(entry) {
            tags.insert(tag);
        }
    }
    if !tags.contains(&256) || !tags.contains(&257) {
        return Err("TIFF IFD does not describe image dimensions".to_owned());
    }
    Ok(())
}

/// Structural validation for sniffed image MIME formats that need extra codecs (HEIC/AVIF/TIFF/
/// SVG). Cheap formats pass through unchanged.
pub fn validate_image_data(data: &[u8], mime: &str) -> Result<(), String> {
    match mime {
        "image/svg+xml" => validate_svg(data),
        "image/tiff" => validate_tiff(data),
        "image/heic" | "image/avif" => {
            if data.len() < 16 || &data[4..8] != b"ftyp" {
                return Err("ISO-BMFF image has no complete ftyp box".to_owned());
            }
            let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
            if size < 16 || data.len() < size {
                return Err("ISO-BMFF image ftyp box is truncated".to_owned());
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Best-effort video MIME sniff from container magic bytes.
pub fn sniff_video_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        if sniff_ftyp_image_mime(bytes).is_some() {
            return None;
        }
        return Some("video/mp4");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"AVI " {
        return Some("video/mp4");
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0xba]) || bytes.starts_with(&[0x00, 0x00, 0x01, 0xb3])
    {
        return Some("video/mpeg");
    }
    None
}

pub fn data_url(bytes: &[u8], mime: &str) -> String {
    format!("data:{mime};base64,{}", BASE64.encode(bytes))
}

pub fn is_image_mime(mime: &str) -> bool {
    mime.to_ascii_lowercase().starts_with("image/")
}

/// Parse a base64 data URL into `(bytes, declared_mime)`.
pub fn parse_data_url(value: &str) -> Result<(Vec<u8>, String), String> {
    let Some((header, payload)) = value.split_once(',') else {
        return Err("data: URL must contain a comma separator".to_owned());
    };
    if !header.to_ascii_lowercase().contains(";base64") {
        return Err("data: URL must be base64-encoded".to_owned());
    }
    let declared = header
        .strip_prefix("data:")
        .unwrap_or(header)
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    let declared = if declared.is_empty() {
        "application/octet-stream"
    } else {
        declared
    };
    if (payload.len() * 3) / 4 > MAX_INGEST_BYTES {
        return Err("data: URL exceeds size limit".to_owned());
    }
    let bytes = BASE64
        .decode(payload.trim())
        .map_err(|error| format!("invalid base64 in data: URL: {error}"))?;
    Ok((bytes, declared.to_ascii_lowercase()))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_user(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    if path == "~"
        && let Some(home) = home_dir()
    {
        return home;
    }
    PathBuf::from(path)
}

fn is_secret_basename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".env"
            | ".env.local"
            | ".env.development"
            | ".env.production"
            | ".env.test"
            | ".env.staging"
            | ".envrc"
            | "auth.json"
            | "auth.lock"
            | "credentials.json"
            | "mcp-tokens"
            | ".anthropic_oauth.json"
            | "google_token.json"
            | "google_client_secret.json"
            | "google_oauth_pending.json"
            | ".netrc"
            | "_netrc"
            | ".pgpass"
            | ".npmrc"
            | ".pypirc"
            | ".git-credentials"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
    ) {
        return true;
    }
    lower.starts_with(".env.") || lower.ends_with(".pem") || lower.ends_with(".key")
}

fn path_is_secret(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if redact::is_secret_file_path(&text) {
        return true;
    }
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_secret_basename)
    {
        return true;
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(text) => Some(text.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let credential_dir = parts.iter().any(|part| {
        matches!(
            part.as_str(),
            ".ssh" | ".aws" | ".gnupg" | ".kube" | ".docker" | ".azure" | "mcp-tokens"
        )
    });
    if credential_dir {
        return true;
    }
    // `.config/gh` and `.config/gcloud`.
    parts.windows(2).any(|pair| {
        (pair[0] == ".config" && matches!(pair[1].as_str(), "gh" | "gcloud"))
            || (pair[0] == ".hermes" && matches!(pair[1].as_str(), "auth.json" | ".env"))
    })
}

/// Error message when `path` names a secret-bearing file; mirrors upstream file_safety copy.
pub fn credential_read_block(raw: &str, path: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !redact::is_secret_file_path(raw)
        && !redact::is_secret_file_path(&resolved.to_string_lossy())
        && !path_is_secret(path)
        && !path_is_secret(&resolved)
    {
        return None;
    }
    let display = resolved.display();
    if resolved
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().starts_with(".env"))
        || redact::is_secret_file_path(raw)
    {
        return Some(format!(
            "Refusing to read secret-bearing environment file or credential store: {display}"
        ));
    }
    Some(format!(
        "Refusing to read secret-bearing credential store: {display}"
    ))
}

async fn check_url(profile: &Path, url: &str) -> Result<(), String> {
    let normalized = crate::web::safety::normalize_url(url);
    if !crate::web::safety::is_safe_url(&normalized, allow_private(profile), &[]).await {
        return Err("Blocked: URL targets a private or internal network address".to_owned());
    }
    Ok(())
}

struct DownloadFailure {
    message: String,
    retryable: bool,
    fatal: bool,
}

impl DownloadFailure {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            fatal: true,
        }
    }
    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            fatal: false,
        }
    }
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            fatal: false,
        }
    }
}

/// Filename-safe fragment for generated media cache prefixes (`openai/gpt-image-2` ->
/// `openai_gpt-image-2`). Mirrors upstream `_model_slug`.
pub fn cache_file_fragment(value: &str) -> String {
    let fragment: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = fragment.trim_matches('_');
    if trimmed.is_empty() {
        "image".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Write generated image bytes into `<profile>/cache/generated/images/`, sniffing the
/// extension from the bytes and returning the canonical path. Mirrors upstream
/// `save_b64_image` / `save_bytes` used by every bundled image provider.
pub fn save_generated_image_bytes(
    profile: &Path,
    bytes: &[u8],
    prefix: &str,
) -> Result<PathBuf, String> {
    if bytes.is_empty() {
        return Err("generated image was empty".to_owned());
    }
    let mime = sniff_image_mime(bytes).unwrap_or("image/png");
    let extension = match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        _ => "png",
    };
    let directory = profile.join("cache/generated/images");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create image cache directory: {error}"))?;
    let path = directory.join(format!(
        "{}_{}.{extension}",
        cache_file_fragment(prefix),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&path, bytes)
        .map_err(|error| format!("Could not save image to cache: {error}"))?;
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

/// Decode a base64 image payload and cache it locally.
pub fn save_generated_image_b64(
    profile: &Path,
    encoded: &str,
    prefix: &str,
) -> Result<PathBuf, String> {
    let bytes = BASE64
        .decode(encoded.trim())
        .map_err(|error| format!("Could not decode generated image data: {error}"))?;
    save_generated_image_bytes(profile, &bytes, prefix)
}

/// Download a generated image URL through the shared SSRF/size/redirect policy into
/// `<profile>/cache/generated/images/` so ephemeral provider URLs survive expiry.
pub async fn save_generated_image_url(
    profile: &Path,
    url: &str,
    prefix: &str,
) -> Result<PathBuf, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("generated image URL is not HTTP(S)".to_owned());
    }
    let (bytes, _content_type) =
        download_url(profile, url, MAX_INGEST_BYTES, Duration::from_secs(60)).await?;
    if bytes.is_empty() {
        return Err("generated image URL was empty".to_owned());
    }
    save_generated_image_bytes(profile, &bytes, prefix)
}

/// Best-effort URL cache: returns the local path when saving succeeds, otherwise the bare URL
/// (upstream `cache_url_best_effort`, used by xAI/DeepInfra delivery URLs that may 404 fast).
pub async fn cache_generated_image_url_best_effort(
    profile: &Path,
    url: &str,
    prefix: &str,
) -> String {
    match save_generated_image_url(profile, url, prefix).await {
        Ok(path) => path.display().to_string(),
        Err(_) => url.to_owned(),
    }
}

/// Download a bounded HTTP(S) media URL through the shared SSRF/redirect/size policy.
pub async fn download_url(
    profile: &Path,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, Option<String>), String> {
    download_with_policy(
        profile,
        url,
        max_bytes,
        timeout,
        DownloadPolicy::NONE,
        &TokioSleeper,
    )
    .await
}

/// Download a media URL with an explicit retry policy and injectable backoff sleeper.
pub async fn download_url_with_policy(
    profile: &Path,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    policy: DownloadPolicy,
    sleeper: &dyn MediaSleeper,
) -> Result<(Vec<u8>, Option<String>), String> {
    download_with_policy(profile, url, max_bytes, timeout, policy, sleeper).await
}

async fn download_with_policy(
    profile: &Path,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    policy: DownloadPolicy,
    sleeper: &dyn MediaSleeper,
) -> Result<(Vec<u8>, Option<String>), String> {
    let attempts = policy.attempts.max(1);
    let mut last_error = String::new();
    for attempt in 0..attempts {
        match download_once(profile, url, max_bytes, timeout).await {
            Ok(result) => return Ok(result),
            Err(failure) => {
                last_error = failure.message;
                let retry = attempt + 1 < attempts
                    && !failure.fatal
                    && (failure.retryable || policy.retry_all);
                if !retry {
                    return Err(last_error);
                }
                let shift = u32::try_from(attempt).unwrap_or(0).min(8);
                let delay = policy.base_delay.saturating_mul(1u32 << shift);
                sleeper.sleep(delay).await;
            }
        }
    }
    Err(last_error)
}

async fn download_once(
    profile: &Path,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, Option<String>), DownloadFailure> {
    check_url(profile, url)
        .await
        .map_err(DownloadFailure::fatal)?;
    let client = crate::web::safety::pinned_client_builder(allow_private(profile), &[])
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|error| DownloadFailure::fatal(error.to_string()))?;
    let mut current = url.to_owned();
    for _ in 0..5 {
        let response = client
            .get(&current)
            .header(reqwest::header::USER_AGENT, "Hermes-Agent")
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    DownloadFailure::retryable("media download timed out")
                } else {
                    DownloadFailure::retryable(format!(
                        "media download failed: {}",
                        error.without_url()
                    ))
                }
            })?;
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Err(DownloadFailure::fatal(format!(
                    "HTTP {} from media URL",
                    status.as_u16()
                )));
            };
            let location = location.to_str().unwrap_or("").trim();
            let next = reqwest::Url::parse(&current)
                .and_then(|base| base.join(location))
                .map_err(|_| DownloadFailure::fatal("invalid redirect target"))?;
            let next_text = next.to_string();
            check_url(profile, &next_text)
                .await
                .map_err(DownloadFailure::fatal)?;
            current = next_text;
            continue;
        }
        if !status.is_success() {
            let message = format!("HTTP {} from media URL", status.as_u16());
            return if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                Err(DownloadFailure::retryable(message))
            } else {
                Err(DownloadFailure::terminal(message))
            };
        }
        if let Some(length) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            && length > max_bytes
        {
            return Err(DownloadFailure::fatal(format!(
                "media too large ({length} bytes, max {max_bytes})"
            )));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|value| !value.is_empty());
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            DownloadFailure::retryable(format!("media download failed: {}", error.without_url()))
        })? {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(DownloadFailure::fatal(format!(
                    "media too large ({} bytes, max {max_bytes})",
                    bytes.len() + chunk.len()
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok((bytes, content_type));
    }
    Err(DownloadFailure::fatal(
        "media download exceeded redirect limit",
    ))
}

/// Resolve a media source (`data:`, `http(s):`, `file://`, local path) with size/MIME/credential
/// policy applied exactly once. Loopback HTTP is allowed only with `allow_private`.
pub async fn resolve_media(
    profile: &Path,
    source: &str,
    kind: MediaKind,
    timeout: Duration,
) -> Result<ResolvedMedia, String> {
    resolve_media_with_sleeper(profile, source, kind, timeout, &TokioSleeper).await
}

/// Resolve a media source with an injectable retry sleeper (deterministic tests).
pub async fn resolve_media_with_sleeper(
    profile: &Path,
    source: &str,
    kind: MediaKind,
    timeout: Duration,
    sleeper: &dyn MediaSleeper,
) -> Result<ResolvedMedia, String> {
    let source = source.trim();
    if source.is_empty() {
        return Err(match kind {
            MediaKind::Image => "image_url is required".to_owned(),
            MediaKind::Video => "video_url is required".to_owned(),
            MediaKind::Audio => "audio file path is required".to_owned(),
        });
    }
    let max_bytes = match kind {
        MediaKind::Image | MediaKind::Video => MAX_INGEST_BYTES,
        MediaKind::Audio => MAX_AUDIO_BYTES,
    };
    if source.starts_with("data:") {
        let (bytes, declared) = parse_data_url(source)?;
        if bytes.len() > max_bytes {
            return Err("media exceeds size limit".to_owned());
        }
        let mime = finalize_mime(source, &bytes, Some(&declared), kind)?;
        return Ok(ResolvedMedia {
            bytes,
            mime,
            origin: "data",
        });
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        let (bytes, content_type) = download_with_policy(
            profile,
            source,
            max_bytes,
            timeout,
            DownloadPolicy::for_kind(kind),
            sleeper,
        )
        .await?;
        if bytes.len() > max_bytes {
            return Err("media exceeds size limit".to_owned());
        }
        let mime = finalize_mime(source, &bytes, content_type.as_deref(), kind)?;
        return Ok(ResolvedMedia {
            bytes,
            mime,
            origin: "http",
        });
    }
    if let Some((scheme, _)) = source.split_once("://")
        && !scheme.eq_ignore_ascii_case("file")
    {
        return Err(format!(
            "Unrecognized media source scheme: '{scheme}://'. Use an http(s) URL, a local file path, a file:// URI, or a data: URL."
        ));
    }
    let raw_path = source
        .strip_prefix("file://")
        .or_else(|| source.strip_prefix("FILE://"))
        .unwrap_or(source);
    crate::workspace::reject_nt_namespace(raw_path, "Read").map_err(|error| error.to_string())?;
    let path = expand_user(raw_path);
    if let Some(block) = credential_read_block(raw_path, &path) {
        return Err(block);
    }
    let metadata = std::fs::metadata(&path)
        .map_err(|_| format!("media file not found: '{}'", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("path is not a regular file: '{}'", path.display()));
    }
    if kind == MediaKind::Video && video_mime_for_path(&path.to_string_lossy()).is_none() {
        return Err(unsupported_video_format(&path.to_string_lossy()));
    }
    let cap = match kind {
        MediaKind::Image => MAX_HOST_IMAGE_BYTES,
        MediaKind::Video | MediaKind::Audio => max_bytes,
    };
    if metadata.len() > cap as u64 {
        return Err("media exceeds size limit".to_owned());
    }
    let bytes = read_bounded_file(&path, cap)?;
    let mime = finalize_mime(&path.to_string_lossy(), &bytes, None, kind)?;
    Ok(ResolvedMedia {
        bytes,
        mime,
        origin: "file",
    })
}

fn read_bounded_file(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|error| format!("media read failed: {error}"))?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("media read failed: {error}"))?;
    if bytes.len() > cap {
        return Err("media exceeds size limit".to_owned());
    }
    if bytes.is_empty() {
        return Err("media file is empty".to_owned());
    }
    Ok(bytes)
}

fn finalize_mime(
    source: &str,
    bytes: &[u8],
    declared: Option<&str>,
    kind: MediaKind,
) -> Result<String, String> {
    match kind {
        MediaKind::Image => {
            if let Some(mime) = sniff_image_mime(bytes) {
                validate_image_data(bytes, mime)
                    .map_err(|error| format!("not an image: {error}"))?;
                return Ok(mime.to_owned());
            }
            if declared.is_some_and(|mime| mime.starts_with("video/"))
                || sniff_video_mime(bytes).is_some()
            {
                return Err("source is not a recognized image".to_owned());
            }
            // Declared image MIME still has to carry recognizable image bytes; a mislabelled
            // text/credential file must not be sent as an image.
            Err("source is not a recognized image".to_owned())
        }
        MediaKind::Video => {
            if sniff_image_mime(bytes).is_some()
                || declared.is_some_and(|mime| mime.starts_with("image/"))
            {
                return Err("source is an image, but this argument takes a video".to_owned());
            }
            if let Some(mime) = sniff_video_mime(bytes) {
                return Ok(mime.to_owned());
            }
            if let Some(mime) = declared.filter(|mime| mime.starts_with("video/")) {
                return Ok(mime.to_owned());
            }
            if source.starts_with("http://") || source.starts_with("https://") {
                return Ok("video/mp4".to_owned());
            }
            if let Some(mime) = video_mime_for_path(source) {
                return Ok(mime.to_owned());
            }
            Err("source is not a recognized video (mp4 expected)".to_owned())
        }
        MediaKind::Audio => Ok(declared
            .filter(|mime| !mime.is_empty() && *mime != "application/octet-stream")
            .unwrap_or("application/octet-stream")
            .to_owned()),
    }
}

/// Read overridden provider endpoints from config/env. Empty strings are ignored.
pub fn endpoint_override(
    profile: &Path,
    configured: &str,
    env_names: &[&str],
    default: &str,
) -> String {
    let value = if !configured.trim().is_empty() {
        configured.trim().to_owned()
    } else {
        env_names
            .iter()
            .find_map(|name| profile_env(profile, name))
            .unwrap_or_default()
    };
    if value.is_empty() {
        default.to_owned()
    } else {
        value.trim_end_matches('/').to_owned()
    }
}

/// Refuse secret-bearing, control-character, traversal or protected-system output paths for TTS.
pub fn validate_audio_output_path(profile: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw
        .chars()
        .any(|c| c.is_control() || c == '\n' || c == '\r' || c == '\0')
    {
        return Err(
            "output_path contains control characters or line separators; use a plain filesystem path"
                .to_owned(),
        );
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(index) = lower.find("media:") {
        let rest =
            raw[index + "media:".len()..].trim_start_matches([' ', '\t', '`', '\'', '"', '*', '_']);
        if rest.starts_with('/') || rest.starts_with('~') || rest.starts_with("~/") {
            return Err("output_path must not contain a media directive (MEDIA:<path>)".to_owned());
        }
    }
    let candidate = expand_user(raw);
    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "output_path contains '..' traversal component: {raw}. Use an absolute path or one relative to the current directory without '..'."
        ));
    }
    if credential_read_block(raw, &candidate).is_some() {
        return Err(format!(
            "output_path targets a protected credential or system path: {}. Choose a normal audio output location.",
            candidate.display()
        ));
    }
    let text = candidate.to_string_lossy().replace('\\', "/");
    let protected = [
        "/etc/", "/usr/", "/bin/", "/sbin/", "/System/", "/proc/", "/sys/",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix));
    if protected {
        return Err(format!(
            "output_path targets a protected credential or system path: {}. Choose a normal audio output location.",
            candidate.display()
        ));
    }
    let profile_text = profile
        .canonicalize()
        .unwrap_or_else(|_| profile.to_path_buf());
    let canonical_candidate = candidate
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .map(|parent| parent.join(candidate.file_name().unwrap_or_default()));
    if let Some(resolved) = &canonical_candidate
        && resolved.starts_with(&profile_text)
    {
        let relative = resolved.strip_prefix(&profile_text).unwrap_or(resolved);
        let first = relative
            .components()
            .next()
            .and_then(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .unwrap_or("");
        if matches!(
            first,
            "memories"
                | "skills"
                | "auth.json"
                | "auth"
                | "mcp-tokens"
                | "config.yaml"
                | ".env"
                | "plugins"
        ) {
            return Err(format!(
                "output_path targets a protected credential or system path: {}. Choose a normal audio output location.",
                candidate.display()
            ));
        }
    }
    Ok(candidate)
}

/// Default TTS audio cache directory under the profile (`cache/audio`).
pub fn default_audio_dir(profile: &Path) -> PathBuf {
    profile.join("cache").join("audio")
}

/// Read a response body with a hard byte cap (`MAX_RESPONSE_BYTES` by default).
pub async fn read_body_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("response read failed: {}", error.without_url()))?
    {
        if bytes.len() + chunk.len() > limit {
            return Err(format!("response exceeded {limit} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// First 300 chars of a vendor error body, redacted, or parsed `error.message`/`detail`/`error`.
pub fn error_detail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        let candidate = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.get("detail").and_then(Value::as_str))
            .or_else(|| value.get("error").and_then(Value::as_str))
            .or_else(|| value.get("message").and_then(Value::as_str));
        if let Some(message) = candidate.filter(|message| !message.trim().is_empty()) {
            let bounded: String = message.trim().chars().take(300).collect();
            return bounded_redacted(&bounded);
        }
    }
    let bounded: String = text.trim().chars().take(300).collect();
    bounded_redacted(&bounded)
}

/// Per-request timeout for media calls.
pub fn timeout_secs(secs: u64) -> Duration {
    Duration::from_secs(secs.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_image_and_video_magic() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"\xff\xd8\xffrest"), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"hello"), None);
        assert_eq!(
            sniff_video_mime(b"\x00\x00\x00\x18ftypmp42"),
            Some("video/mp4")
        );
        assert_eq!(video_mime_for_path("clip.MP4"), Some("video/mp4"));
        assert_eq!(video_mime_for_path("clip.flv"), None);
    }

    #[test]
    fn sniffs_iso_bmff_still_brands_and_validates_svg_tiff() {
        let mut avif = vec![0u8; 24];
        avif[3] = 24;
        avif[4..8].copy_from_slice(b"ftyp");
        avif[8..12].copy_from_slice(b"mif1");
        avif[16..20].copy_from_slice(b"avif");
        assert_eq!(sniff_image_mime(&avif), Some("image/avif"));
        assert!(validate_image_data(&avif, "image/avif").is_ok());
        let truncated = vec![0u8; 24];
        assert!(validate_image_data(&truncated, "image/avif").is_err());
        assert!(validate_svg(br#"<svg xmlns="http://www.w3.org/2000/svg"><rect/></svg>"#).is_ok());
        assert!(validate_svg(b"<svg><script>alert(1)</script></svg>").is_err());
        assert!(validate_svg(b"<svg onload=\"x()\"></svg>").is_err());
        assert!(validate_svg(b"<svg><image href=\"https://evil.example/x\"/></svg>").is_err());
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        for tag in [256u16, 257u16] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&3u16.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert!(validate_tiff(&tiff).is_ok());
        assert!(validate_tiff(b"II*\0\xff\xff\xff\xff").is_err());
    }

    #[test]
    fn data_urls_roundtrip_and_reject_malformed() {
        let encoded = data_url(b"hello", "text/plain");
        let (bytes, mime) = parse_data_url(&encoded).unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(mime, "text/plain");
        assert!(parse_data_url("data:text/plain,hello").is_err());
        assert!(parse_data_url("data:text/plain;base64,***").is_err());
        assert!(parse_data_url("no-comma").is_err());
    }

    #[test]
    fn credential_guard_blocks_env_symlink_and_store_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let secret = temporary.path().join(".env");
        std::fs::write(&secret, "OPENAI_API_KEY=sk-x\n").unwrap();
        assert!(credential_read_block(secret.to_str().unwrap(), &secret).is_some());
        #[cfg(unix)]
        {
            let disguised = temporary.path().join("video.mp4");
            std::os::unix::fs::symlink(&secret, &disguised).unwrap();
            let block = credential_read_block(disguised.to_str().unwrap(), &disguised).unwrap();
            assert!(block.contains("secret-bearing"), "{block}");
        }
        let ssh = temporary.path().join(".ssh/id_rsa");
        assert!(path_is_secret(&ssh));
        let normal = temporary.path().join("photo.png");
        assert!(credential_read_block(normal.to_str().unwrap(), &normal).is_none());
    }

    #[test]
    fn mime_sniffing_handles_query_urls_brands_and_cross_kind_sources() {
        assert_eq!(
            video_mime_for_path("https://cdn.test/clip.mp4?token=abc#t=1"),
            Some("video/mp4")
        );
        assert_eq!(
            unsupported_video_format("https://cdn.test/clip.flv?token=abc"),
            "Unsupported video format: '.flv'. Supported: .avi, .mkv, .mov, .mp4, .mpeg, .mpg, .webm"
        );
        let mut avif = vec![0u8; 24];
        avif[3] = 24;
        avif[4..8].copy_from_slice(b"ftyp");
        avif[8..12].copy_from_slice(b"mif1");
        avif[16..20].copy_from_slice(b"avif");
        assert_eq!(sniff_video_mime(&avif), None);
        assert_eq!(
            sniff_video_mime(b"\x00\x00\x00\x18ftypmp42"),
            Some("video/mp4")
        );
        let error = finalize_mime("still.mp4", b"GIF89a", None, MediaKind::Video).unwrap_err();
        assert!(error.contains("source is an image"), "{error}");
        let error = finalize_mime(
            "clip.png",
            b"\x00\x00\x00\x18ftypmp42",
            None,
            MediaKind::Image,
        )
        .unwrap_err();
        assert!(error.contains("not a recognized image"), "{error}");
        let gif = finalize_mime("x", b"GIF89a", Some("image/gif"), MediaKind::Image).unwrap();
        assert_eq!(gif, "image/gif");
    }

    #[test]
    fn output_path_policy_rejects_traversal_directive_and_secrets() {
        let temporary = tempfile::tempdir().unwrap();
        assert!(validate_audio_output_path(temporary.path(), "../x.mp3").is_err());
        assert!(validate_audio_output_path(temporary.path(), "MEDIA:/tmp/x.mp3").is_err());
        assert!(validate_audio_output_path(temporary.path(), "/tmp/.env").is_err());
        assert!(validate_audio_output_path(temporary.path(), "/etc/passwd").is_err());
        assert!(validate_audio_output_path(temporary.path(), "line\nbreak.mp3").is_err());
        let ok = temporary.path().join("out.mp3");
        assert!(validate_audio_output_path(temporary.path(), ok.to_str().unwrap()).is_ok());
    }
}
