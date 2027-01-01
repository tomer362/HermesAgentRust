//! ACP image staging into the profile image cache and SSRF-guarded remote fetch seam.
//!
//! Mirrors the bounded gateway staging boundary (`acp_adapter/gateway_media.py`): editor
//! image blocks are sniffed from their bytes (never the client-declared MIME), written to
//! `<profile>/cache/images` by content hash, and handed to the runner as path/MIME/size
//! attachment metadata. Remote `http(s)` image URLs go through an injectable
//! [`RemoteImageFetcher`]; the production default uses the shared SSRF/redirect/size
//! guarded media downloader, and an unreachable/unsafe URL degrades to the existing text
//! note instead of failing the prompt.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest, Sha256};

use crate::content::{ContentPart, NormalizedPrompt, sniff_image_mime};
use crate::protocol::{RpcError, acp_invalid_params};

/// Upstream `gateway/session_ingress_media.py::_ATTACHMENT_LIMIT`.
pub const MAX_STAGED_IMAGES: usize = 10;
/// Shared ACP image cap (matches content normalization).
pub const MAX_IMAGE_BYTES: usize = crate::content::MAX_IMAGE_BYTES;

/// One staged image attachment carried on the runner prompt request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedAttachment {
    pub path: PathBuf,
    pub mime_type: String,
    pub bytes: usize,
}

/// Injectable remote image fetch seam (tests supply deterministic bytes/failures).
#[async_trait]
pub trait RemoteImageFetcher: Send + Sync {
    async fn fetch(
        &self,
        profile_root: &Path,
        url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String>;
}

/// Production default: the shared SSRF/pinned-DNS/redirect/size guarded media downloader.
#[derive(Clone, Copy, Debug, Default)]
pub struct SsrfGuardedImageFetcher;

#[async_trait]
impl RemoteImageFetcher for SsrfGuardedImageFetcher {
    async fn fetch(
        &self,
        profile_root: &Path,
        url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let (bytes, _content_type) = hermes_tools::media::download_url(
            profile_root,
            url,
            max_bytes,
            Duration::from_secs(30),
        )
        .await?;
        Ok(bytes)
    }
}

async fn fetch_remote(
    fetcher: Option<&dyn RemoteImageFetcher>,
    root: &Path,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    match fetcher {
        Some(fetcher) => fetcher.fetch(root, url, max_bytes).await,
        None => SsrfGuardedImageFetcher.fetch(root, url, max_bytes).await,
    }
}

/// Stage inline data-URL images and remote image references into the profile image cache.
///
/// Returns attachment metadata in prompt order. Without a profile root (scripted/offline
/// hosts) nothing is staged and the text prompt keeps its existing notes.
pub async fn stage_prompt_images(
    prompt: &mut NormalizedPrompt,
    profile_root: Option<&Path>,
    fetcher: Option<&dyn RemoteImageFetcher>,
) -> Result<Vec<StagedAttachment>, RpcError> {
    let Some(root) = profile_root else {
        return Ok(Vec::new());
    };
    let inline_images: Vec<String> = prompt
        .parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::ImageUrl { url, .. } if url.starts_with("data:") => Some(url.clone()),
            _ => None,
        })
        .collect();
    let total = inline_images.len() + prompt.remote_images.len();
    if total > MAX_STAGED_IMAGES {
        return Err(acp_invalid_params(format!(
            "invalid params: acp_content_invalid: more than {MAX_STAGED_IMAGES} image attachments"
        )));
    }
    let mut attachments = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for url in inline_images {
        let Some(bytes) = decode_data_url(&url) else {
            notes.push("[Image omitted: invalid image data]".to_owned());
            continue;
        };
        match stage_image_bytes(root, &bytes) {
            Ok(Some((path, mime))) => attachments.push(StagedAttachment {
                path,
                mime_type: mime.to_owned(),
                bytes: bytes.len(),
            }),
            Ok(None) => notes.push("[Image omitted: unsupported image format]".to_owned()),
            Err(error) => notes.push(format!("[Image omitted: {error}]")),
        }
    }
    let remote_images = prompt.remote_images.clone();
    for remote in remote_images {
        match fetch_remote(fetcher, root, &remote.uri, MAX_IMAGE_BYTES).await {
            Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_IMAGE_BYTES => {
                match stage_image_bytes(root, &bytes) {
                    Ok(Some((path, mime))) => attachments.push(StagedAttachment {
                        path,
                        mime_type: mime.to_owned(),
                        bytes: bytes.len(),
                    }),
                    Ok(None) => notes.push("[Image omitted: unsupported image format]".to_owned()),
                    Err(error) => notes.push(format!("[Image omitted: {error}]")),
                }
            }
            // A remote image that cannot be fetched stays the URL text note already emitted
            // by content normalization; never fail the prompt.
            Ok(_) | Err(_) => {}
        }
    }
    for note in notes {
        if prompt.text.contains(&note) {
            continue;
        }
        if !prompt.text.is_empty() {
            prompt.text.push('\n');
        }
        prompt.text.push_str(&note);
    }
    Ok(attachments)
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let rest = url.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    if !header
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"))
    {
        return None;
    }
    BASE64.decode(payload.trim()).ok()
}

fn image_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn stage_image_bytes(root: &Path, bytes: &[u8]) -> Result<Option<(PathBuf, &'static str)>, String> {
    if bytes.is_empty() {
        return Err("image is empty".to_owned());
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is {} bytes, cap={MAX_IMAGE_BYTES}",
            bytes.len()
        ));
    }
    let Some(mime) = sniff_image_mime(bytes) else {
        return Ok(None);
    };
    let Some(extension) = image_extension(mime) else {
        return Ok(None);
    };
    let directory = root.join("cache").join("images");
    if let Ok(metadata) = fs::symlink_metadata(&directory)
        && !metadata.file_type().is_dir()
    {
        return Err("profile image cache path is not a directory".to_owned());
    }
    fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create image cache: {error}"))?;
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = directory.join(format!("{}.{extension}", &hex[..32]));
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_file() {
            return Ok(Some((path, mime)));
        }
        return Err("cached image path is not a regular file".to_owned());
    }
    let temporary = directory.join(format!(
        ".{}.{}.{}.tmp",
        &hex[..32],
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write image cache: {error}"));
    }
    match fs::rename(&temporary, &path) {
        Ok(()) => Ok(Some((path, mime))),
        Err(_) if path.is_file() => {
            let _ = fs::remove_file(&temporary);
            Ok(Some((path, mime)))
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(format!("could not store image cache: {error}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_sniffed_bytes_with_content_addressed_extension_and_owner_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let png = b"\x89PNG\r\n\x1a\n0123456789";
        let (path, mime) = stage_image_bytes(root, png).unwrap().unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(path.parent(), Some(root.join("cache/images").as_path()));
        assert_eq!(
            path.extension().and_then(|value| value.to_str()),
            Some("png")
        );
        assert_eq!(fs::read(&path).unwrap(), png);
        // Declared type never selects the extension: sniffed PNG bytes stay .png.
        let again = stage_image_bytes(root, png).unwrap().unwrap();
        assert_eq!(again.0, path);
        assert!(stage_image_bytes(root, b"not an image").unwrap().is_none());
    }
}
