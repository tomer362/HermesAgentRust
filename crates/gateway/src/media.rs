//! Native media-delivery policy for gateway attachments.
//!
//! Ports the path-safety slice of upstream `gateway/platforms/base.py`
//! (`validate_media_delivery_path`) and `gateway/media_policy.py`: strict mode, the operator
//! allowlist, the system/home/profile credential denylist and the recency window. It also owns
//! the trusted media cache writer (`cache_media_bytes` → `<profile>/cache/<kind>`) and the
//! SSRF/redirect-checked downloader used by the Discord and Slack adapters (Slack CDN allowlist,
//! HTML sign-in rejection, size cap, bounded retry). It also owns magic-byte sniffing for the
//! inbound image/audio cache, bounded BMP/ICO -> PNG image transcoding, and the per-profile
//! connector download roots trusted by the delivery policy. Also owns connect-time DNS-pinned
//! media downloads, Docker container-path translation, bounded HEIC/AVIF/TIFF/SVG validation and
//! transcoding, and the ffmpeg audio/voice transcoding seam. Remaining gaps: remote sandbox
//! fetches (SSH/Modal/etc.).

use std::borrow::Cow;
use std::fs;
use std::io;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use hermes_config::document as doc;
use hermes_config::web::Cidr;
use hermes_tools::web::safety::{self, DnsLookup};
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};

mod docker;
mod transcode;

pub use docker::DockerMediaPaths;
pub use hermes_tools::media::{validate_image_data, validate_svg, validate_tiff};
pub use transcode::{
    MediaRunOutput, MediaRunner, ProcessMediaRunner, TranscodeTools, find_binary,
    ogg_opus_duration, transcode_audio_bytes_to_ogg_opus_with_tools, transcode_audio_to_ogg_opus,
    transcode_audio_to_ogg_opus_with_tools, transcode_image_to_png_bounded,
    transcode_image_with_tools,
};

/// System prefixes where delivery is never allowed.
const DENIED_PREFIXES: [&str; 9] = [
    "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/var/log", "/var/lib", "/var/run",
];
/// Credential/config directories under the user's home.
const DENIED_HOME_SUBPATHS: [&str; 9] = [
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".config",
    ".azure",
    ".gcloud",
    "Library/Keychains",
];
/// Credential stores at a Hermes home root, denied per path. Mirrors upstream
/// `_ROOT_CREDENTIAL_PATHS` (`gateway/platforms/base.py:780`): `HOME_ENV_FILES`, the google/anthropic
/// token files, `SECRET_CACHE_STORES` and `CREDENTIAL_STORE_DIRS`
/// (`hermes_cli/home_data_layout.py:36-49`), `webapp`, `sessions`, `browser-profile` and the
/// state/kanban SQLite stores with their WAL/SHM/journal sidecars.
const DENIED_PROFILE_PATHS: &[&str] = &[
    ".env",
    ".op.env",
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "auth/google_oauth.json",
    "webhook_subscriptions.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "webapp",
    "sessions",
    "browser-profile",
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "state.db-journal",
    "kanban.db",
    "kanban.db-wal",
    "kanban.db-shm",
    "kanban.db-journal",
];
/// Cache subdirectories trusted unconditionally.
const CACHE_SUBDIRS: [&str; 6] = [
    "images",
    "audio",
    "videos",
    "documents",
    "screenshots",
    "generated",
];
const LEGACY_CACHE_DIRS: [&str; 5] = [
    "image_cache",
    "audio_cache",
    "video_cache",
    "document_cache",
    "browser_screenshots",
];
const DEFAULT_RECENT_SECONDS: f64 = 600.0;
/// Upstream `CONNECTOR_DOWNLOADS_SUBDIR`: host connector downloads are deliverable artifacts.
const CONNECTOR_DOWNLOADS_SUBDIRS: [&str; 2] = ["downloads", "connectors"];

/// The gateway's media-delivery policy for one profile.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaPolicy {
    pub strict: bool,
    pub allow_dirs: Vec<PathBuf>,
    pub trust_recent: bool,
    pub trust_recent_seconds: f64,
    profile: PathBuf,
    home: Option<PathBuf>,
    docker: Option<DockerMediaPaths>,
}

impl MediaPolicy {
    /// Parse `gateway.strict`, `gateway.media_delivery_allow_dirs`,
    /// `gateway.trust_recent_files` and `gateway.trust_recent_files_seconds` from config.yaml.
    pub fn from_config(source: &str, profile: &Path) -> Self {
        let config = doc::merged_config(source).unwrap_or(Value::Null);
        let field = |name: &str| {
            doc::get_path(&config, &format!("gateway.{name}"))
                .ok()
                .flatten()
                .cloned()
        };
        // An unparseable value must read fail-safe: strict on, recent-file trust off. A missing
        // key keeps the documented default (strict off, trust recent on).
        let flag = |value: Option<&Value>, default: bool, fail_safe: bool| match value {
            None => default,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => {
                match text.trim().trim_matches('"').to_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => fail_safe,
                }
            }
            _ => fail_safe,
        };
        let strict = flag(field("strict").as_ref(), false, true);
        let trust_recent = flag(field("trust_recent_files").as_ref(), true, false);
        let trust_recent_seconds = match field("trust_recent_files_seconds") {
            Some(Value::Number(number)) => number.as_f64().unwrap_or(DEFAULT_RECENT_SECONDS),
            Some(Value::String(text)) => text
                .trim()
                .parse::<f64>()
                .ok()
                .unwrap_or(DEFAULT_RECENT_SECONDS),
            _ => DEFAULT_RECENT_SECONDS,
        }
        .max(0.0);
        let allow_dirs = match field("media_delivery_allow_dirs") {
            Some(Value::String(text)) => split_allow_dirs(&text),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(expand_tilde)
                .collect(),
            _ => Vec::new(),
        };
        // Upstream reads these from env vars bridged from config; env wins (media_policy.py:93-140).
        let env_flag = |name: &str, current: bool, default: bool| match std::env::var(name) {
            Ok(value) if !value.is_empty() => flag(Some(&Value::String(value)), default, default),
            _ => current,
        };
        let strict = env_flag("HERMES_MEDIA_DELIVERY_STRICT", strict, false);
        let trust_recent = env_flag("HERMES_MEDIA_TRUST_RECENT_FILES", trust_recent, true);
        let trust_recent_seconds = std::env::var("HERMES_MEDIA_TRUST_RECENT_SECONDS")
            .ok()
            .and_then(|text| text.trim().parse::<f64>().ok())
            .map_or(trust_recent_seconds, |seconds| seconds.max(0.0));
        let mut allow_dirs = allow_dirs;
        if let Ok(text) = std::env::var("HERMES_MEDIA_ALLOW_DIRS")
            && !text.is_empty()
        {
            allow_dirs = split_allow_dirs(&text);
        }
        let docker = DockerMediaPaths::from_config(source, profile);
        Self {
            strict,
            allow_dirs,
            trust_recent,
            trust_recent_seconds,
            profile: profile.to_owned(),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
            docker,
        }
    }

    /// Override the Docker media path translator (tests and explicit deployment wiring).
    #[must_use]
    pub fn with_docker_paths(mut self, paths: DockerMediaPaths) -> Self {
        self.docker = Some(paths);
        self
    }

    /// The cache roots trusted unconditionally (upstream `MEDIA_DELIVERY_SAFE_ROOTS` and
    /// `_profile_cache_roots`): the canonical cache layout and the legacy `*_cache` dirs.
    pub fn cache_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for home in self.credential_homes() {
            roots.extend(
                CACHE_SUBDIRS
                    .iter()
                    .map(|subdir| home.join("cache").join(subdir)),
            );
            roots.extend(LEGACY_CACHE_DIRS.iter().map(|dir| home.join(dir)));
            roots.push(
                home.join(CONNECTOR_DOWNLOADS_SUBDIRS[0])
                    .join(CONNECTOR_DOWNLOADS_SUBDIRS[1]),
            );
        }
        roots
    }

    /// Validate a model-emitted media path; returns the resolved path when delivery is allowed.
    /// Docker container-absolute paths (`/workspace/...`, `/root/...`, configured mounts) are
    /// translated to their host sandbox files first.
    pub fn validate(&self, raw: &str, now: f64) -> Option<PathBuf> {
        self.validate_with_context(raw, now, "", "", "")
    }

    /// [`validate`] with optional session/workspace binding for Docker sandbox selection.
    pub fn validate_with_context(
        &self,
        raw: &str,
        now: f64,
        session_key: &str,
        workspace_key: &str,
        workspace_cwd: &str,
    ) -> Option<PathBuf> {
        let raw = raw.trim();
        let expanded = expand_tilde(raw);
        let translated = self
            .docker
            .as_ref()
            .filter(|_| raw.starts_with('/'))
            .and_then(|docker| docker.translate(raw, session_key, workspace_key, workspace_cwd));
        let resolved = match translated {
            Some(path) => {
                if !path.is_file() {
                    return None;
                }
                path
            }
            None => {
                if !expanded.is_absolute() {
                    return None;
                }
                let resolved = fs::canonicalize(&expanded).ok()?;
                if !resolved.is_file() {
                    return None;
                }
                resolved
            }
        };
        if is_project_env_basename(&resolved) {
            return None;
        }
        for root in self
            .cache_roots()
            .into_iter()
            .chain(self.allow_dirs.iter().cloned())
        {
            if let Ok(root) = fs::canonicalize(root)
                && path_is_within(&resolved, &root)
            {
                return Some(resolved);
            }
        }
        if self.denied(&resolved) {
            return None;
        }
        if !self.strict {
            return Some(resolved);
        }
        let window = if self.trust_recent {
            self.trust_recent_seconds
        } else {
            0.0
        };
        if window > 0.0 && recently_produced(&resolved, now, window) {
            return Some(resolved);
        }
        None
    }

    /// Every Hermes home whose credential stores are denied: the active profile, the shared root
    /// and every `<root>/profiles/*` (upstream `_credential_home_roots`, base.py:~830).
    fn credential_homes(&self) -> Vec<PathBuf> {
        let canonical = |root: &Path| fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let profile = canonical(&self.profile);
        let mut homes = vec![profile.clone()];
        let root = match profile.parent() {
            Some(parent)
                if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") =>
            {
                parent.parent().map(Path::to_path_buf)
            }
            _ => Some(profile.clone()),
        };
        if let Some(root) = root {
            homes.push(root.clone());
            if let Ok(entries) = fs::read_dir(root.join("profiles")) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        homes.push(canonical(&entry.path()));
                    }
                }
            }
        }
        homes.sort();
        homes.dedup();
        homes
    }

    /// Upstream `_media_delivery_denied_paths` + `_path_under_denied_prefix`.
    fn denied(&self, path: &Path) -> bool {
        let canonical = |root: &Path| fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let own_home = self.home.as_deref().map(canonical);
        let mut roots: Vec<PathBuf> = DENIED_PREFIXES.iter().map(PathBuf::from).collect();
        let mut account_homes: Vec<PathBuf> = self.home.iter().cloned().collect();
        let credential_homes = self.credential_homes();
        for home in &credential_homes {
            // `terminal.home_mode: profile` hands tool subprocesses `<home>/home` as HOME.
            account_homes.push(home.join("home"));
            roots.extend(
                DENIED_PROFILE_PATHS
                    .iter()
                    .map(|relative| home.join(relative)),
            );
        }
        for home in &account_homes {
            roots.extend(DENIED_HOME_SUBPATHS.iter().map(|sub| home.join(sub)));
        }
        for home in &credential_homes {
            if let Ok(boards) = fs::read_dir(home.join("kanban/boards")) {
                for board in boards.flatten().filter(|board| board.path().is_dir()) {
                    for name in [
                        "kanban.db",
                        "kanban.db-wal",
                        "kanban.db-shm",
                        "kanban.db-journal",
                    ] {
                        roots.push(board.path().join(name));
                    }
                }
            }
        }
        roots.into_iter().any(|root| {
            let root = canonical(&root);
            path_is_within(path, &root) && own_home.as_deref() != Some(root.as_path())
        })
    }
}

/// Upstream `_media_delivery_allowed_roots` (base.py:821): split on the platform path separator
/// (`std::env::split_paths`), then each chunk on `,`; keep absolute entries only.
fn split_allow_dirs(text: &str) -> Vec<PathBuf> {
    std::env::split_paths(text)
        .flat_map(|chunk| {
            chunk
                .to_string_lossy()
                .split(',')
                .map(|raw| expand_tilde(raw.trim()))
                .collect::<Vec<_>>()
        })
        .filter(|path| path.is_absolute())
        .collect()
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return std::env::var("HOME").map_or_else(|_| PathBuf::from(raw), PathBuf::from);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Project-local secret env files, judged on the resolved name.
fn is_project_env_basename(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let lowered = name.to_ascii_lowercase();
            lowered == ".env"
                || lowered == ".op.env"
                || lowered == ".envrc"
                || lowered.starts_with(".env.")
        })
        .unwrap_or(false)
}

fn recently_produced(path: &Path, now: f64, window: f64) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| now - elapsed.as_secs_f64() <= window)
        .unwrap_or(false)
}

/// Upstream `_FTYP_BRANDS`: ISO-BMFF still-image brands (`ftyp` at 4..8, major brand at 8..12,
/// compatible brands every 4 bytes from 16). The scan is bounded by the declared ftyp box size so
/// brands in a following box are never read; AV1 brands win over generic HEIF brands (`mif1`).
fn ftyp_image_mime(data: &[u8]) -> Option<&'static str> {
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return None;
    }
    // The ftyp box's own size field must cover size+type+brand+version and fit in the payload.
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if size < 16 || data.len() < size {
        return None;
    }
    let limit = size.min(data.len());
    let mut brands: Vec<&[u8]> = Vec::with_capacity(1 + limit.saturating_sub(16) / 4);
    brands.push(&data[8..12]);
    let mut offset = 16;
    while offset + 4 <= limit {
        brands.push(&data[offset..offset + 4]);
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

/// Upstream `_sniff_mime_from_bytes`: detect an image MIME from magic bytes (None when unknown).
pub fn sniff_image_mime(data: &[u8]) -> Option<&'static str> {
    if data.is_empty() {
        return None;
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if data.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if let Some(mime) = ftyp_image_mime(data) {
        return Some(mime);
    }
    if data.starts_with(b"II*\x00") || data.starts_with(b"MM\x00*") {
        return Some("image/tiff");
    }
    if data.starts_with(b"\x00\x00\x01\x00") {
        return Some("image/x-icon");
    }
    // SVG is text: look for an <svg tag near the start (skip BOM/whitespace).
    let head = data[..data.len().min(512)]
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .collect::<Vec<_>>();
    let lowered = head.iter().map(u8::to_ascii_lowercase).collect::<Vec<_>>();
    if (lowered.starts_with(b"<?xml") || lowered.starts_with(b"<svg"))
        && lowered.windows(4).any(|window| window == b"<svg")
    {
        return Some("image/svg+xml");
    }
    None
}

/// Upstream `base_image_sniff._looks_like_image`: the gate protecting the inbound image cache
/// from HTML sign-in pages and arbitrary downloaded bytes.
pub fn looks_like_image(data: &[u8]) -> bool {
    if data.len() >= 4
        && (data.starts_with(b"\x89PNG\r\n\x1a\n")
            || data.starts_with(b"\xff\xd8\xff")
            || data.starts_with(b"GIF87a")
            || data.starts_with(b"GIF89a")
            || data.starts_with(b"BM")
            || (data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP"))
    {
        return true;
    }
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if size < 16 || data.len() < size {
        return false;
    }
    matches!(ftyp_image_mime(data), Some("image/heic" | "image/avif"))
}

/// Upstream `speech.audio_container.sniff_container`: identify an audio/AV container by magic.
pub fn sniff_audio_container(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        if data.len() >= 12
            && (data[8..12].eq_ignore_ascii_case(b"m4a ")
                || data[8..12].eq_ignore_ascii_case(b"m4b "))
        {
            return Some("m4a");
        }
        return Some("mp4");
    }
    if data.starts_with(b"OggS") {
        return Some("ogg");
    }
    if data.starts_with(b"fLaC") {
        return Some("flac");
    }
    if data.starts_with(b"ID3") {
        return Some("mp3");
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some("wav");
    }
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        return Some(if (data[1] & 0xF6) == 0xF0 {
            "aac"
        } else {
            "mp3"
        });
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("webm");
    }
    None
}

/// Upstream `sniff_audio_ext`: container-matching extension, falling back to `fallback_ext`.
/// Generic MP4 maps to `.m4a` because callers already claimed audio.
pub fn sniff_audio_extension(data: &[u8], fallback_ext: &str) -> String {
    let fallback = sanitize_extension(fallback_ext);
    let Some(container) = sniff_audio_container(data) else {
        return fallback;
    };
    match container {
        "mp4" => ".m4a".to_owned(),
        other => format!(".{other}"),
    }
}

/// Pure-Rust bounded image transcoder: decode a magic-verified BMP/ICO image under a
/// byte/dimension limit and re-encode PNG. HEIC/AVIF/TIFF/SVG go through
/// [`transcode_image_with_tools`] (validated first, then bounded external decoding).
pub fn transcode_image_to_png(data: &[u8]) -> Option<Vec<u8>> {
    use image::{ImageFormat, ImageReader, Limits};
    let mime = sniff_image_mime(data)?;
    let format = match mime {
        "image/bmp" => ImageFormat::Bmp,
        "image/x-icon" => ImageFormat::Ico,
        _ => return None,
    };
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .ok()?;
    Some(png)
}

fn normalize_cached_image<'a>(
    bytes: &'a [u8],
    requested_ext: &str,
    tools: &TranscodeTools,
) -> io::Result<(Cow<'a, [u8]>, String)> {
    let Some(detected_mime) = sniff_image_mime(bytes) else {
        let snippet = String::from_utf8_lossy(&bytes[..bytes.len().min(80)]);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Refusing to cache non-image data as {requested_ext} (starts with: {snippet:?})"
            ),
        ));
    };
    match Some(detected_mime) {
        Some("image/png") => Ok((Cow::Borrowed(bytes), ".png".to_owned())),
        Some("image/jpeg") => Ok((Cow::Borrowed(bytes), ".jpg".to_owned())),
        Some("image/gif") => Ok((Cow::Borrowed(bytes), ".gif".to_owned())),
        Some("image/webp") => Ok((Cow::Borrowed(bytes), ".webp".to_owned())),
        Some(mime) if matches!(mime, "image/bmp" | "image/x-icon") => {
            let transcoded = transcode_image_to_png(bytes).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Refusing to cache undecodable {mime} image data"),
                )
            })?;
            Ok((Cow::Owned(transcoded), ".png".to_owned()))
        }
        Some(mime)
            if matches!(
                mime,
                "image/heic" | "image/avif" | "image/tiff" | "image/svg+xml"
            ) =>
        {
            if let Err(error) = validate_image_data(bytes, mime) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Refusing to cache invalid {mime} image: {error}"),
                ));
            }
            match transcode_image_with_tools(tools, bytes, mime) {
                Ok(transcoded) => Ok((Cow::Owned(transcoded), ".png".to_owned())),
                Err(error) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Refusing to cache {mime} image: transcoding is not supported or failed ({error})"
                    ),
                )),
            }
        }
        Some(mime) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Refusing to cache {mime} image: transcoding is not supported in this build"),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Refusing to cache unknown image data as {requested_ext}"),
        )),
    }
}

/// Media cache subdirectory (upstream `IMAGE_CACHE_DIR`, `AUDIO_CACHE_DIR`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
}

impl MediaKind {
    pub fn subdir(self) -> &'static str {
        match self {
            Self::Image => "images",
            Self::Audio => "audio",
            Self::Video => "videos",
            Self::Document => "documents",
        }
    }

    pub fn from_mime(mime: &str) -> Self {
        let mime = mime.to_ascii_lowercase();
        if mime.starts_with("image/") {
            Self::Image
        } else if mime.starts_with("audio/") {
            Self::Audio
        } else if mime.starts_with("video/") {
            Self::Video
        } else {
            Self::Document
        }
    }
}

impl MediaPolicy {
    /// Load the policy from `<profile>/config.yaml`.
    pub fn from_profile(profile: &Path) -> Self {
        let source = hermes_config::profile_config::read_config(profile).unwrap_or_default();
        Self::from_config(&source, profile)
    }
}

/// Sanitize a file extension to a short dot-prefixed alphanumeric suffix.
pub fn sanitize_extension(ext: &str) -> String {
    let cleaned: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        ".bin".to_owned()
    } else {
        format!(".{cleaned}")
    }
}

/// Pick a cache extension based on a MIME type.
pub fn extension_for_mime(mime: &str, default: &str) -> String {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let known = match mime.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/webm" => "webm",
        "audio/mp4" | "audio/m4a" | "audio/aac" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "application/json" => "json",
        _ => {
            let subtype = mime.split('/').nth(1).unwrap_or("");
            if subtype.is_empty() {
                default.trim_start_matches('.')
            } else {
                subtype
            }
        }
    };
    sanitize_extension(known)
}

/// Write downloaded bytes into the profile's trusted media cache, keyed by content hash.
///
/// The returned path is under `<profile>/cache/<images|audio|videos|documents>`, one of the
/// [`MediaPolicy::cache_roots`] roots, so outbound validation trusts it unconditionally.
pub fn cache_media_bytes(
    profile: &Path,
    kind: MediaKind,
    ext: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    cache_media_bytes_with_tools(profile, kind, ext, bytes, &TranscodeTools::discover())
}

/// [`cache_media_bytes`] with explicit external transcode tools (tests/fake runners).
pub fn cache_media_bytes_with_tools(
    profile: &Path,
    kind: MediaKind,
    ext: &str,
    bytes: &[u8],
    tools: &TranscodeTools,
) -> io::Result<PathBuf> {
    let (content, extension): (Cow<'_, [u8]>, String) = match kind {
        MediaKind::Image => normalize_cached_image(bytes, ext, tools)?,
        MediaKind::Audio => (Cow::Borrowed(bytes), sniff_audio_extension(bytes, ext)),
        _ => (Cow::Borrowed(bytes), sanitize_extension(ext)),
    };
    let directory = profile.join("cache").join(kind.subdir());
    fs::create_dir_all(&directory)?;
    let mut hasher = Sha256::new();
    hasher.update(content.as_ref());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = directory.join(format!("{}{extension}", &hex[..32]));
    if path.is_file() {
        return Ok(path);
    }
    let temporary = directory.join(format!(".{}.{}.tmp", &hex[..32], std::process::id()));
    fs::write(&temporary, content.as_ref())?;
    match fs::rename(&temporary, &path) {
        Ok(()) => Ok(path),
        Err(_) if path.is_file() => {
            let _ = fs::remove_file(&temporary);
            Ok(path)
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// Result of fetching remote media: bytes plus the response content-type.
#[derive(Debug, Clone)]
pub struct FetchedMedia {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

/// Options controlling an authenticated inbound media fetch.
#[derive(Clone)]
pub struct FetchPolicy {
    /// The SSRF gate's `allow_private_urls` setting (default false).
    pub allow_private: bool,
    pub fake_ip_ranges: Vec<Cidr>,
    /// Hard byte cap; 0 means unlimited.
    pub max_bytes: u64,
    /// Slack file downloads attach a bearer token and must stay on Slack's CDN hosts.
    pub require_slack_cdn: bool,
    /// Maximum redirect hops (upstream Slack allows 3).
    pub max_redirects: usize,
    /// Optional DNS lookup override shared by the URL pre-check and the connect-time pinned
    /// resolver (tests/embedders); `None` uses the system resolver.
    pub dns_lookup: Option<DnsLookup>,
    /// Proxy environment variable name for the pinned media client (`DISCORD_PROXY`, ...).
    pub proxy_platform_env: Option<&'static str>,
    /// Explicit configured `proxy_url` (YAML) for the pinned media client.
    pub configured_proxy: Option<String>,
}

impl std::fmt::Debug for FetchPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FetchPolicy")
            .field("allow_private", &self.allow_private)
            .field("fake_ip_ranges", &self.fake_ip_ranges)
            .field("max_bytes", &self.max_bytes)
            .field("require_slack_cdn", &self.require_slack_cdn)
            .field("max_redirects", &self.max_redirects)
            .field("has_dns_lookup", &self.dns_lookup.is_some())
            .field("proxy_platform_env", &self.proxy_platform_env)
            .field("has_configured_proxy", &self.configured_proxy.is_some())
            .finish()
    }
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            allow_private: false,
            fake_ip_ranges: Vec::new(),
            max_bytes: 32 * 1024 * 1024,
            require_slack_cdn: false,
            max_redirects: 3,
            dns_lookup: None,
            proxy_platform_env: None,
            configured_proxy: None,
        }
    }
}

/// Whether `url` is an https Slack CDN URL (upstream `_is_slack_cdn_url`).
pub fn is_slack_cdn_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    host == "slack.com"
        || host == "slack-files.com"
        || host.ends_with(".slack.com")
        || host.ends_with(".slack-files.com")
}

/// Validate an inbound download URL before any network I/O.
pub async fn validate_fetch_url(url: &str, policy: &FetchPolicy) -> Result<(), String> {
    if policy.require_slack_cdn && !is_slack_cdn_url(url) {
        return Err(format!(
            "Blocked non-Slack-CDN file URL (token-exfiltration protection): {}",
            safe_url_for_log(url)
        ));
    }
    if !safety::is_safe_url_with_lookup(
        url,
        policy.allow_private,
        &policy.fake_ip_ranges,
        policy.dns_lookup.as_ref(),
    )
    .await
    {
        return Err(format!(
            "Blocked unsafe file URL (SSRF protection): {}",
            safe_url_for_log(url)
        ));
    }
    Ok(())
}

/// The connect-time DNS-pinned async client builder for `policy`: DNS answers are validated
/// inside the resolver (the only place rebinding can be stopped); Host/SNI stay the original
/// hostname.
pub fn download_client_builder(policy: &FetchPolicy) -> reqwest::ClientBuilder {
    match policy.dns_lookup.as_ref() {
        Some(lookup) => safety::pinned_client_builder_with_lookup(
            policy.allow_private,
            &policy.fake_ip_ranges,
            Arc::clone(lookup),
        ),
        None => safety::pinned_client_builder(policy.allow_private, &policy.fake_ip_ranges),
    }
}

/// Blocking counterpart of [`download_client_builder`] for synchronous host-allowlisted fetch
/// seams (dashboard media proxy, Buzz attachment downloads). Keeps the same connect-time DNS
/// pinning and Host/SNI preservation.
pub fn blocking_download_client_builder(policy: &FetchPolicy) -> reqwest::blocking::ClientBuilder {
    match policy.dns_lookup.as_ref() {
        Some(lookup) => safety::pinned_blocking_client_builder_with_lookup(
            policy.allow_private,
            &policy.fake_ip_ranges,
            Arc::clone(lookup),
        ),
        None => {
            safety::pinned_blocking_client_builder(policy.allow_private, &policy.fake_ip_ranges)
        }
    }
}

/// Build the shared connect-time DNS-pinned, no-auto-redirect client used for media downloads.
pub fn pinned_download_client(policy: &FetchPolicy) -> Result<reqwest::Client, String> {
    crate::proxy::apply_proxy(
        download_client_builder(policy),
        policy.proxy_platform_env.unwrap_or(""),
        policy.configured_proxy.as_deref(),
    )
    .redirect(reqwest::redirect::Policy::none())
    .timeout(Duration::from_secs(30))
    .build()
    .map_err(|error| format!("failed to build pinned media download client: {error}"))
}

fn reqwest_error_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let detail = cause.to_string();
        if !detail.is_empty() && !text.contains(&detail) {
            text.push_str(": ");
            text.push_str(&detail);
        }
        source = cause.source();
    }
    text
}

fn safe_url_for_log(url: &str) -> String {
    let url = url.split('?').next().unwrap_or(url);
    url.chars().take(120).collect()
}

/// Fetch remote media with SSRF checks on the initial URL and every redirect hop, retrying
/// 429/5xx/transport failures up to three times with 1.5s/3s backoff (upstream Slack contract).
pub async fn fetch_media(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
    policy: &FetchPolicy,
) -> Result<FetchedMedia, String> {
    let headers: Vec<(String, String)> = bearer
        .map(|token| vec![("Authorization".to_owned(), format!("Bearer {token}"))])
        .unwrap_or_default();
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    fetch_media_with_headers(client, url, &header_refs, policy).await
}

/// Fetch remote media sending explicit request headers on validated hops.
pub async fn fetch_media_with_headers(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    policy: &FetchPolicy,
) -> Result<FetchedMedia, String> {
    let _ = client;
    validate_fetch_url(url, policy).await?;
    let pinned = pinned_download_client(policy)?;
    let mut last_error = String::new();
    for attempt in 0..3u64 {
        match fetch_once(&pinned, url, headers, policy).await {
            Ok(media) => return Ok(media),
            Err(FetchFailure::Fatal(message)) => return Err(message),
            Err(FetchFailure::Retryable(message)) => {
                last_error = message;
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(1500 * (attempt + 1)))
                        .await;
                }
            }
        }
    }
    Err(last_error)
}

enum FetchFailure {
    Fatal(String),
    Retryable(String),
}

async fn fetch_once(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    policy: &FetchPolicy,
) -> Result<FetchedMedia, FetchFailure> {
    let mut current = url.to_owned();
    let mut headers: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let mut redirects = 0usize;
    loop {
        let mut request = client
            .get(&current)
            .timeout(std::time::Duration::from_secs(30));
        for (name, value) in &headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().await.map_err(|error| {
            let detail = reqwest_error_text(&error);
            if detail.contains("Blocked request") || detail.contains("private/internal") {
                FetchFailure::Fatal(format!("media download blocked at connect: {detail}"))
            } else {
                FetchFailure::Retryable(format!("media download failed: {detail}"))
            }
        })?;
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
            else {
                return Err(FetchFailure::Fatal(
                    "redirect had no Location header".to_owned(),
                ));
            };
            let base = Url::parse(&current).map_err(|e| FetchFailure::Fatal(e.to_string()))?;
            let target = base
                .join(location)
                .map_err(|e| FetchFailure::Fatal(format!("invalid redirect target: {e}")))?
                .to_string();
            if redirects >= policy.max_redirects {
                return Err(FetchFailure::Fatal(format!(
                    "Too many Slack file redirects (maximum {})",
                    policy.max_redirects
                )));
            }
            validate_fetch_url(&target, policy)
                .await
                .map_err(|message| {
                    FetchFailure::Fatal(message.replace("file URL", "file redirect"))
                })?;
            let origin_changed = Url::parse(&current)
                .ok()
                .zip(Url::parse(&target).ok())
                .is_some_and(|(from, to)| {
                    from.scheme() != to.scheme()
                        || from.host_str() != to.host_str()
                        || from.port_or_known_default() != to.port_or_known_default()
                });
            // Slack CDN redirects (Enterprise Grid files→files-origin) keep the bearer; generic
            // downloads must not leak credentials to a different origin.
            if origin_changed && !policy.require_slack_cdn {
                headers.clear();
            }
            current = target;
            redirects += 1;
            continue;
        }
        if status.as_u16() == 429 || status.is_server_error() {
            return Err(FetchFailure::Retryable(format!(
                "media download failed with HTTP {}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(FetchFailure::Fatal(format!(
                "media download failed with HTTP {}",
                status.as_u16()
            )));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(mime) = content_type.as_deref()
            && mime.to_ascii_lowercase().contains("text/html")
        {
            return Err(FetchFailure::Fatal(format!(
                "Slack returned HTML instead of media (content-type: {mime}); check bot scopes and file permissions"
            )));
        }
        let declared = response.content_length().unwrap_or(0);
        if policy.max_bytes > 0 && declared > policy.max_bytes {
            return Err(FetchFailure::Fatal(format!(
                "Attachment too large: {declared} bytes exceeds cap {}",
                policy.max_bytes
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| FetchFailure::Retryable(format!("media download failed: {error}")))?;
        if policy.max_bytes > 0 && bytes.len() as u64 > policy.max_bytes {
            return Err(FetchFailure::Fatal(format!(
                "Attachment too large: {} bytes exceeds cap {}",
                bytes.len(),
                policy.max_bytes
            )));
        }
        return Ok(FetchedMedia {
            bytes: bytes.to_vec(),
            content_type,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn policy(profile: &Path, source: &str) -> MediaPolicy {
        MediaPolicy::from_config(source, profile)
    }

    fn now() -> f64 {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    #[test]
    fn cache_files_and_operator_dirs_are_allowed() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let cache = profile.join("cache/images");
        fs::create_dir_all(&cache).unwrap();
        let image = cache.join("out.png");
        fs::write(&image, b"png").unwrap();
        let operator = temporary.path().join("operator");
        fs::create_dir_all(&operator).unwrap();
        let report = operator.join("report.pdf");
        fs::write(&report, b"pdf").unwrap();
        let policy = policy(
            profile,
            &format!(
                "gateway:\n  strict: true\n  media_delivery_allow_dirs: {}\n",
                operator.display()
            ),
        );
        assert!(policy.strict);
        assert_eq!(
            policy.validate(image.to_str().unwrap(), now()),
            Some(fs::canonicalize(&image).unwrap())
        );
        assert_eq!(
            policy.validate(report.to_str().unwrap(), now()),
            Some(fs::canonicalize(&report).unwrap())
        );
    }

    #[test]
    fn env_files_and_system_paths_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let env = profile.join(".env");
        fs::write(&env, b"KEY=x").unwrap();
        let policy = policy(profile, "");
        assert_eq!(policy.validate(env.to_str().unwrap(), now()), None);
        assert_eq!(policy.validate("/etc/passwd", now()), None);
    }

    #[test]
    fn home_credentials_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path().join("profile");
        let home = temporary.path().join("account-home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        let candidate = ssh.join("id_rsa");
        fs::write(&candidate, b"secret").unwrap();
        let mut policy = policy(&profile, "");
        policy.home = Some(home);
        assert_eq!(
            policy.validate(candidate.to_str().unwrap(), now()),
            None,
            "home SSH credentials must be denied even outside strict mode"
        );
    }

    #[test]
    fn strict_mode_requires_recency_and_non_strict_allows_old_files() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let file = temporary.path().join("artifact.bin");
        fs::write(&file, b"data").unwrap();
        let strict = policy(profile, "gateway:\n  strict: true\n");
        assert_eq!(
            strict.validate(file.to_str().unwrap(), now()),
            Some(fs::canonicalize(&file).unwrap())
        );
        assert_eq!(
            strict.validate(file.to_str().unwrap(), now() + 10_000.0),
            None
        );
        let relaxed = policy(profile, "");
        assert_eq!(
            relaxed.validate(file.to_str().unwrap(), now() + 10_000.0),
            Some(fs::canonicalize(&file).unwrap())
        );
    }

    #[test]
    fn profile_credential_stores_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let store = profile.join("sessions");
        fs::create_dir_all(&store).unwrap();
        let file = store.join("transcript.json");
        fs::write(&file, b"secret").unwrap();
        let policy = policy(profile, "");
        assert_eq!(policy.validate(file.to_str().unwrap(), now()), None);
    }

    #[test]
    fn other_profiles_and_new_credential_paths_are_denied() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("hermes");
        let own = root.join("profiles/work");
        let other = root.join("profiles/other");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(other.join("auth")).unwrap();
        let policy = policy(&own, "");
        for relative in [
            ".anthropic_oauth.json",
            "google_token.json",
            "auth/google_oauth.json",
            "webhook_subscriptions.json",
            "bws_cache.json",
            "op_cache.json",
            "photon-sidecar.json",
            "state.db-journal",
            "kanban.db-wal",
            "backend_migration/.env.bak",
            "browser-profile/Cookies",
            "home/.ssh/id_rsa",
        ] {
            for home in [&own, &other, &root] {
                let file = home.join(relative);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, b"secret").unwrap();
                assert_eq!(
                    policy.validate(file.to_str().unwrap(), now()),
                    None,
                    "{file:?}"
                );
            }
        }
        let board = root.join("kanban/boards/b1");
        fs::create_dir_all(&board).unwrap();
        fs::write(board.join("kanban.db"), b"x").unwrap();
        assert_eq!(
            policy.validate(board.join("kanban.db").to_str().unwrap(), now()),
            None
        );
        let ok = own.join("notes.txt");
        fs::write(&ok, b"fine").unwrap();
        assert!(policy.validate(ok.to_str().unwrap(), now()).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_into_denied_roots_are_resolved_first() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("hermes");
        let own = root.join("profiles/work");
        let other = root.join("profiles/other");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("auth.json"), b"secret").unwrap();
        let link = temporary.path().join("innocent.txt");
        std::os::unix::fs::symlink(other.join("auth.json"), &link).unwrap();
        let policy = policy(&own, "");
        assert_eq!(policy.validate(link.to_str().unwrap(), now()), None);
    }

    #[test]
    fn magic_bytes_validate_images_and_audio_extensions() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"\xff\xd8\xffrest"), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89arest"), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\x00\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime(b"BMrest"), Some("image/bmp"));
        assert_eq!(sniff_image_mime(b"<html><body>login</body></html>"), None);
        assert!(!looks_like_image(b"<html><body>login</body></html>"));
        assert!(!looks_like_image(b"not a png"));
        // A tiny/truncated ftyp box is not an image even if it contains a brand token.
        assert_eq!(sniff_image_mime(b"\x00\x00\x00\x0cftypheic"), None);
        assert!(!looks_like_image(b"\x00\x00\x00\x0cftypheic"));
        let mut heic = vec![0u8; 24];
        heic[3] = 24;
        heic[4..8].copy_from_slice(b"ftyp");
        heic[8..12].copy_from_slice(b"heic");
        assert_eq!(sniff_image_mime(&heic), Some("image/heic"));
        assert!(looks_like_image(&heic));

        assert_eq!(sniff_audio_container(b"OggSrest"), Some("ogg"));
        assert_eq!(sniff_audio_extension(b"OggSrest", ".bin"), ".ogg");
        assert_eq!(sniff_audio_container(b"fLaCrest"), Some("flac"));
        assert_eq!(sniff_audio_container(b"ID3rest"), Some("mp3"));
        assert_eq!(
            sniff_audio_container(b"RIFF\x00\x00\x00\x00WAVEfmt "),
            Some("wav")
        );
        let mut m4a = vec![0u8; 16];
        m4a[4..8].copy_from_slice(b"ftyp");
        m4a[8..12].copy_from_slice(b"M4A ");
        assert_eq!(sniff_audio_container(&m4a), Some("m4a"));
        assert_eq!(sniff_audio_extension(b"unknown", ".ogg"), ".ogg");
    }

    #[test]
    fn cache_validates_images_sniffs_audio_and_transcodes_bmp_to_png() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let png = b"\x89PNG\r\n\x1a\npngbytes";
        let path = cache_media_bytes(profile, MediaKind::Image, ".jpg", png).unwrap();
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("png"));
        assert_eq!(fs::read(&path).unwrap(), png);

        let html = cache_media_bytes(profile, MediaKind::Image, ".png", b"<html>sign in</html>");
        assert!(html.is_err());
        assert!(html.unwrap_err().to_string().contains("non-image"));

        let audio = cache_media_bytes(profile, MediaKind::Audio, ".bin", b"OggSvoice").unwrap();
        assert_eq!(audio.extension().and_then(|ext| ext.to_str()), Some("ogg"));
        assert_eq!(fs::read(&audio).unwrap(), b"OggSvoice");

        // BMP transcodes to PNG under the cache writer.
        use image::{ImageFormat, Rgb, RgbImage};
        let mut bmp = Vec::new();
        RgbImage::from_pixel(2, 2, Rgb([200, 10, 20]))
            .write_to(&mut std::io::Cursor::new(&mut bmp), ImageFormat::Bmp)
            .unwrap();
        assert_eq!(sniff_image_mime(&bmp), Some("image/bmp"));
        let transcoded = cache_media_bytes(profile, MediaKind::Image, ".bmp", &bmp).unwrap();
        assert_eq!(
            transcoded.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );
        let bytes = fs::read(&transcoded).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(transcode_image_to_png(&bmp).is_some());
        assert!(transcode_image_to_png(png).is_none());

        // HEIC is a recognized image but outside the bounded transcoding slice.
        let mut heic = vec![0u8; 24];
        heic[3] = 24;
        heic[4..8].copy_from_slice(b"ftyp");
        heic[8..12].copy_from_slice(b"heic");
        let err = cache_media_bytes(profile, MediaKind::Image, ".heic", &heic).unwrap_err();
        assert!(err.to_string().contains("not supported"));
    }

    #[test]
    fn connector_download_roots_are_trusted_delivery_roots() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path().join("profiles/work");
        let connector = profile.join("downloads").join("connectors");
        fs::create_dir_all(&connector).unwrap();
        let file = connector.join("export.pdf");
        fs::write(&file, b"pdf").unwrap();
        let policy = policy(&profile, "gateway:\n  strict: true\n");
        assert!(
            policy
                .cache_roots()
                .iter()
                .any(|root| root.ends_with("downloads/connectors"))
        );
        // Old connector downloads stay trusted even under strict mode/recency checks.
        assert_eq!(
            policy.validate(file.to_str().unwrap(), now() + 100_000.0),
            Some(fs::canonicalize(&file).unwrap())
        );
        let outside = profile.join("secret.txt");
        fs::write(&outside, b"secret").unwrap();
        assert_eq!(
            policy.validate(outside.to_str().unwrap(), now() + 100_000.0),
            None
        );
    }

    #[test]
    fn unknown_flag_values_parse_fail_safe() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let file = profile.join("artifact.bin");
        fs::write(&file, b"data").unwrap();
        let policy = policy(
            profile,
            "gateway:\n  strict: enabled\n  trust_recent_files: maybe\n",
        );
        assert!(policy.strict);
        assert!(!policy.trust_recent);
        assert_eq!(policy.validate(file.to_str().unwrap(), now()), None);
    }
    #[test]
    fn avif_compatible_brand_wins_over_generic_heif_major_brand_and_box_is_bounded() {
        let mut avif = vec![0u8; 24];
        avif[3] = 24;
        avif[4..8].copy_from_slice(b"ftyp");
        avif[8..12].copy_from_slice(b"mif1");
        avif[16..20].copy_from_slice(b"avif");
        assert_eq!(sniff_image_mime(&avif), Some("image/avif"));
        // A brand after the declared ftyp box is not scanned.
        let mut bounded = avif.clone();
        bounded[3] = 16;
        bounded.resize(32, 0);
        bounded[16..20].copy_from_slice(b"av01");
        bounded[20..24].copy_from_slice(b"avif");
        assert_eq!(sniff_image_mime(&bounded), Some("image/heic"));
    }

    #[test]
    fn cache_validates_transcodes_and_rejects_invalid_heic_tiff_svg() {
        use std::sync::Mutex;
        struct PngRunner {
            calls: Mutex<Vec<Vec<String>>>,
        }
        impl transcode::MediaRunner for PngRunner {
            fn run(
                &self,
                _program: &str,
                args: &[String],
                _timeout: Duration,
            ) -> Result<MediaRunOutput, String> {
                self.calls.lock().unwrap().push(args.to_vec());
                let target = if let Some(position) = args.iter().position(|arg| arg == "-o") {
                    args.get(position + 1).cloned().unwrap_or_default()
                } else if let Some(value) = args
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--export-filename="))
                {
                    value.to_owned()
                } else {
                    args.last().cloned().unwrap_or_default()
                };
                fs::write(target, b"\x89PNG\r\n\x1a\nconverted").unwrap();
                Ok(MediaRunOutput {
                    status: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
        }
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let runner = Arc::new(PngRunner {
            calls: Mutex::new(Vec::new()),
        });
        let tools = TranscodeTools::with_runner(runner.clone());

        // Safe SVG validates and rasterizes to PNG.
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>";
        let path =
            cache_media_bytes_with_tools(profile, MediaKind::Image, ".svg", svg, &tools).unwrap();
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("png"));
        assert!(fs::read(&path).unwrap().starts_with(b"\x89PNG"));
        // Script-bearing SVG is rejected before any tool runs.
        let calls_before = runner.calls.lock().unwrap().len();
        let unsafe_svg = b"<svg><script>alert(1)</script></svg>";
        let error =
            cache_media_bytes_with_tools(profile, MediaKind::Image, ".svg", unsafe_svg, &tools)
                .unwrap_err();
        assert!(error.to_string().contains("invalid"), "{error}");
        assert_eq!(runner.calls.lock().unwrap().len(), calls_before);

        // Valid baseline TIFF transcodes to PNG; malformed TIFF is rejected.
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
        let path = cache_media_bytes_with_tools(profile, MediaKind::Image, ".tiff", &tiff, &tools)
            .unwrap();
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("png"));
        let error = cache_media_bytes_with_tools(
            profile,
            MediaKind::Image,
            ".tiff",
            b"II*\0\xff\xff\xff\xff",
            &tools,
        )
        .unwrap_err();
        assert!(error.to_string().contains("invalid"), "{error}");

        // HEIC uses the ffmpeg seam when available.
        let mut heic = vec![0u8; 24];
        heic[3] = 24;
        heic[4..8].copy_from_slice(b"ftyp");
        heic[8..12].copy_from_slice(b"heic");
        let path = cache_media_bytes_with_tools(profile, MediaKind::Image, ".heic", &heic, &tools)
            .unwrap();
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("png"));
    }

    #[test]
    fn docker_policy_translates_container_paths_before_policy_checks() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let profile = root.join("profiles/work");
        fs::create_dir_all(&profile).unwrap();
        let paths = DockerMediaPaths {
            volumes: Vec::new(),
            cache_mounts: Vec::new(),
            persistent: true,
            mount_cwd_to_workspace: false,
            shared_container_key: String::new(),
            sandbox_dir: root.join("sandboxes"),
            profile_key: "profile:work".to_owned(),
            terminal_cwd: None,
        };
        let profile_key = hermes_exec::sanitize_task_id_for_path("profile:work");
        let workspace_file = root
            .join("sandboxes")
            .join("docker")
            .join(&profile_key)
            .join("workspace")
            .join("out.png");
        fs::create_dir_all(workspace_file.parent().unwrap()).unwrap();
        fs::write(&workspace_file, b"png").unwrap();
        let policy = policy(&profile, "gateway:\n  strict: true\n").with_docker_paths(paths);
        assert_eq!(
            policy.validate("/workspace/out.png", now()),
            Some(fs::canonicalize(&workspace_file).unwrap())
        );
        assert_eq!(policy.validate("/workspace/ghost.png", now()), None);
        // The container's /root/.hermes credential surface is never translated via the home mount.
        let secret = root
            .join("sandboxes")
            .join("docker")
            .join(&profile_key)
            .join("home")
            .join(".hermes/auth.json");
        fs::create_dir_all(secret.parent().unwrap()).unwrap();
        fs::write(&secret, b"secret").unwrap();
        assert_eq!(policy.validate("/root/.hermes/auth.json", now()), None);
    }

    #[tokio::test]
    async fn media_fetch_pins_dns_at_connect_time_and_blocks_rebinding() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_server() -> (
            SocketAddr,
            Arc<AtomicUsize>,
            tokio::task::JoinHandle<Vec<u8>>,
        ) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = accepted.clone();
            let handle = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buffer = vec![0u8; 2048];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = buffer[..read].to_vec();
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 16\r\nConnection: close\r\n\r\n\x89PNG\r\n\x1a\npngbytes",
                    )
                    .await;
                request
            });
            (address, accepted, handle)
        }

        // First lookup (pre-check) sees a public IP, connect-time lookup returns loopback:
        // the pinned resolver rejects before any socket connects.
        let (address, accepted, handle) = spawn_server().await;
        let lookups = Arc::new(AtomicUsize::new(0));
        let counter = lookups.clone();
        let lookup: DnsLookup = Arc::new(move |_host: &str| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))])
            } else {
                Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))])
            }
        });
        let policy = FetchPolicy {
            allow_private: false,
            dns_lookup: Some(lookup),
            ..FetchPolicy::default()
        };
        let error = fetch_media(
            &reqwest::Client::new(),
            &format!("http://rebind.test:{}/media.png", address.port()),
            None,
            &policy,
        )
        .await
        .expect_err("private connect-time answer must be blocked");
        assert!(
            error.contains("Blocked request") || error.contains("private/internal"),
            "{error}"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
        handle.abort();

        // Control: explicit allow_private connects to the vetted loopback answer and preserves
        // the Host header/SNI hostname.
        let (address, accepted, handle) = spawn_server().await;
        let lookup: DnsLookup =
            Arc::new(|_host: &str| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
        let policy = FetchPolicy {
            allow_private: true,
            dns_lookup: Some(lookup),
            ..FetchPolicy::default()
        };
        let media = fetch_media(
            &reqwest::Client::new(),
            &format!("http://pinned.test:{}/media.png", address.port()),
            None,
            &policy,
        )
        .await
        .expect("pinned loopback answer is dialed");
        assert_eq!(media.bytes, b"\x89PNG\r\n\x1a\npngbytes");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        let request = handle.await.unwrap();
        let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
        assert!(
            request.contains(&format!("host: pinned.test:{}", address.port())),
            "{request}"
        );
    }
}
