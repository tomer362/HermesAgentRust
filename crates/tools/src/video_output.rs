//! Retrying, cached local video output downloads.
//!
//! Generated-video providers return short-lived delivery URLs. This module downloads them into
//! `<profile>/cache/generated/videos` through the shared media download policy, retrying
//! transient failures with the injectable [`MediaSleeper`] seam, and caches the result under a
//! deterministic URL fingerprint so repeated calls reuse a non-empty cached file while an
//! empty/truncated cache entry is refreshed from the provider URL. Failures return `None` so
//! callers keep the original URL in the response envelope.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::media::{self, DownloadPolicy, MediaSleeper, TokioSleeper};

const MAX_VIDEO_OUTPUT_BYTES: usize = 200 * 1024 * 1024;
const VIDEO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Injectable seam for materializing provider video output URLs locally.
#[async_trait]
pub trait VideoOutputDownloader: Send + Sync {
    async fn download(
        &self,
        profile: &Path,
        provider: &str,
        provider_base_url: &str,
        url: &str,
    ) -> Option<PathBuf>;
}

/// Production downloader: shared SSRF/size policy, video retry ladder with exponential backoff
/// through the injected sleeper, and an idempotent local cache keyed by URL fingerprint.
pub struct RetryingVideoOutputDownloader {
    sleeper: Arc<dyn MediaSleeper>,
    policy: DownloadPolicy,
    max_bytes: usize,
    timeout: Duration,
}

impl Default for RetryingVideoOutputDownloader {
    fn default() -> Self {
        Self {
            sleeper: Arc::new(TokioSleeper),
            policy: DownloadPolicy::VIDEO,
            max_bytes: MAX_VIDEO_OUTPUT_BYTES,
            timeout: VIDEO_DOWNLOAD_TIMEOUT,
        }
    }
}

impl RetryingVideoOutputDownloader {
    pub fn with_sleeper(sleeper: Arc<dyn MediaSleeper>) -> Self {
        Self {
            sleeper,
            ..Self::default()
        }
    }

    pub fn with_policy(mut self, policy: DownloadPolicy) -> Self {
        self.policy = policy;
        self
    }
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

fn video_error_type(content_type: Option<&str>, bytes: &[u8], url: &str) -> Option<&'static str> {
    if let Some(content_type) = content_type {
        let content_type = content_type.split(';').next().unwrap_or("").trim();
        if !content_type.is_empty() && !content_type.starts_with("video/") {
            return None;
        }
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        || content_type == Some("video/webm")
        || url.to_ascii_lowercase().contains(".webm")
    {
        Some("webm")
    } else if content_type == Some("video/quicktime") || url.to_ascii_lowercase().contains(".mov") {
        Some("mov")
    } else if content_type == Some("video/x-matroska") || url.to_ascii_lowercase().contains(".mkv")
    {
        Some("mkv")
    } else {
        Some("mp4")
    }
}

/// Filename-safe cache key for a provider output URL.
pub fn cache_key(url: &str) -> String {
    let digest = Sha256::digest(url.trim().as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn cached_video(directory: &Path, provider: &str, key: &str) -> Option<PathBuf> {
    let prefix = format!("{provider}-video-{key}.");
    let entries = std::fs::read_dir(directory).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name()?.to_str()?;
        if !name.starts_with(&prefix) {
            continue;
        }
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
                return Some(std::fs::canonicalize(&path).unwrap_or(path));
            }
            Ok(_) => {
                // Empty/truncated cache entry: remove so the fresh download can refresh it.
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
    None
}

/// Write generated video bytes into `<profile>/cache/generated/videos` under a deterministic
/// `<provider>-video-<key>.<ext>` name, replacing any previous partial file atomically.
pub fn save_video_output_bytes(
    profile: &Path,
    provider: &str,
    key: &str,
    bytes: &[u8],
    content_type: Option<&str>,
    url_hint: &str,
) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    let extension = video_error_type(content_type, bytes, url_hint)?;
    let provider = provider.trim().to_ascii_lowercase();
    let directory = profile.join("cache/generated/videos");
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!("{provider}-video-{key}.{extension}"));
    let temp_path = directory.join(format!("{provider}-video-{key}.{extension}.part"));
    std::fs::write(&temp_path, bytes).ok()?;
    std::fs::rename(&temp_path, &path).ok()?;
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

#[async_trait]
impl VideoOutputDownloader for RetryingVideoOutputDownloader {
    async fn download(
        &self,
        profile: &Path,
        provider: &str,
        provider_base_url: &str,
        url: &str,
    ) -> Option<PathBuf> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return None;
        }
        if is_loopback(provider_base_url) && !is_loopback(url) {
            // A local fake provider must never trigger a public network fetch.
            return None;
        }
        let provider = provider.trim().to_ascii_lowercase();
        let directory = profile.join("cache/generated/videos");
        let key = cache_key(url);
        if let Some(path) = cached_video(&directory, &provider, &key) {
            return Some(path);
        }
        let (bytes, content_type) = media::download_url_with_policy(
            profile,
            url,
            self.max_bytes,
            self.timeout,
            self.policy,
            self.sleeper.as_ref(),
        )
        .await
        .ok()?;
        if bytes.is_empty() {
            return None;
        }
        save_video_output_bytes(
            profile,
            &provider,
            &key,
            &bytes,
            content_type.as_deref(),
            url,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_are_deterministic_and_filesystem_safe() {
        let first = cache_key("https://cdn.example/video.mp4?token=abc");
        let second = cache_key("https://cdn.example/video.mp4?token=abc");
        let other = cache_key("https://cdn.example/video.mp4?token=def");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert_eq!(first.len(), 16);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn extension_sniffing_rejects_non_video_content_types() {
        assert_eq!(video_error_type(Some("video/webm"), b"x", ""), Some("webm"));
        assert_eq!(
            video_error_type(Some("video/mp4"), b"x", "a.mov"),
            Some("mov")
        );
        assert_eq!(
            video_error_type(None, &[0x1a, 0x45, 0xdf, 0xa3], ""),
            Some("webm")
        );
        assert_eq!(video_error_type(Some("text/html"), b"<html>", ""), None);
    }
}
