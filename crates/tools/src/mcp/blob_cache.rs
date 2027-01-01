//! Materialization of MCP binary content blobs into the profile's cache directories.
//!
//! Upstream `tools/mcp/content.py` caches MCP image/audio blocks (`MEDIA:` tags) and decodes
//! embedded resource blobs into the document cache so the model can read them with ordinary
//! file tools. This module keeps that behavior behind an injectable [`McpBlobCache`] seam:
//! [`FileBlobCache`] writes atomically into `<profile>/cache/{documents,images,audio}/` with a
//! sanitized, content-addressed filename; [`MemoryBlobCache`] is a bounded in-memory store for
//! tests/embedders.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

pub const CACHE_DOCUMENTS_SUBDIR: &str = "cache/documents";
pub const CACHE_IMAGES_SUBDIR: &str = "cache/images";
pub const CACHE_AUDIO_SUBDIR: &str = "cache/audio";
const MAX_FILENAME_CHARS: usize = 150;
const MAX_MEMORY_BLOBS: usize = 256;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Which cache directory a blob belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlobKind {
    Document,
    Image,
    Audio,
}

impl BlobKind {
    pub fn subdir(self) -> &'static str {
        match self {
            Self::Document => CACHE_DOCUMENTS_SUBDIR,
            Self::Image => CACHE_IMAGES_SUBDIR,
            Self::Audio => CACHE_AUDIO_SUBDIR,
        }
    }

    pub fn fallback_extension(self, mime_type: &str) -> &'static str {
        let mime = mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match mime.as_str() {
            "image/png" => ".png",
            "image/jpeg" | "image/jpg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            "image/svg+xml" => ".svg",
            "audio/wav" | "audio/x-wav" | "audio/wave" => ".wav",
            "audio/mpeg" | "audio/mp3" => ".mp3",
            "audio/ogg" | "audio/opus" => ".ogg",
            "audio/webm" => ".webm",
            "audio/flac" => ".flac",
            "application/pdf" => ".pdf",
            "application/json" => ".json",
            "application/ogg" => ".ogg",
            "application/zip" => ".zip",
            "text/plain" => ".txt",
            "text/html" => ".html",
            "text/csv" => ".csv",
            _ => match self {
                Self::Document => ".bin",
                Self::Image => ".png",
                Self::Audio => ".ogg",
            },
        }
    }
}

/// One stored blob record (also used as the memory-store inspection view).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedBlob {
    pub kind: BlobKind,
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub path: String,
}

/// Injectable binary-blob cache seam.
pub trait McpBlobCache: Send + Sync {
    /// Persist `bytes` and return the readable path placed in the model-facing marker.
    fn store(
        &self,
        kind: BlobKind,
        filename_hint: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<String, String>;
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_filename_hint(hint: &str, kind: BlobKind, mime_type: &str) -> String {
    let decoded = percent_decode(hint);
    let path_part = decoded
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or("");
    let mut cleaned: String = path_part
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.starts_with('.') {
        cleaned.remove(0);
    }
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        cleaned = format!("resource{}", kind.fallback_extension(mime_type));
    }
    if cleaned.chars().count() > MAX_FILENAME_CHARS {
        let ext = Path::new(&cleaned)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && value.len() <= 12)
            .map(|value| format!(".{value}"))
            .unwrap_or_default();
        let stem_budget = MAX_FILENAME_CHARS.saturating_sub(ext.chars().count());
        let stem: String = cleaned
            .chars()
            .take(cleaned.chars().count().saturating_sub(ext.chars().count()))
            .take(stem_budget)
            .collect();
        cleaned = format!("{stem}{ext}");
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = format!("resource{}", kind.fallback_extension(mime_type));
    }
    cleaned
}

fn content_addressed_name(
    kind: BlobKind,
    filename_hint: &str,
    mime_type: &str,
    bytes: &[u8],
) -> String {
    let safe = sanitize_filename_hint(filename_hint, kind, mime_type);
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.update(b"\0");
    hasher.update(kind.subdir().as_bytes());
    hasher.update(b"\0");
    hasher.update(safe.as_bytes());
    let digest = hasher.finalize();
    let prefix: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{prefix}_{safe}")
}

/// File-backed profile cache rooted at the profile home (`cache/documents`, `cache/images`,
/// `cache/audio`). Writes are atomic and private (`0600` files on Unix, `0700` directories).
#[derive(Clone, Debug)]
pub struct FileBlobCache {
    root: PathBuf,
}

impl FileBlobCache {
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        Self {
            root: profile_root.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir_for(&self, kind: BlobKind) -> PathBuf {
        self.root.join(kind.subdir())
    }
}

#[cfg(unix)]
fn ensure_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn ensure_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    ensure_dir(parent)?;
    let temp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

impl McpBlobCache for FileBlobCache {
    fn store(
        &self,
        kind: BlobKind,
        filename_hint: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<String, String> {
        let name = content_addressed_name(kind, filename_hint, mime_type, bytes);
        let path = self.dir_for(kind).join(name);
        write_atomic(&path, bytes).map_err(|error| error.to_string())?;
        Ok(path.to_string_lossy().into_owned())
    }
}

/// Bounded in-memory cache for tests and embedders; keeps insertion order and evicts the oldest
/// entries beyond [`MAX_MEMORY_BLOBS`] bounded slots.
#[derive(Clone, Default)]
pub struct MemoryBlobCache {
    entries: Arc<Mutex<VecDeque<CachedBlob>>>,
    max_entries: usize,
}

impl MemoryBlobCache {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::new())),
            max_entries: MAX_MEMORY_BLOBS,
        }
    }

    pub fn with_limit(max_entries: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::new())),
            max_entries: max_entries.max(1),
        }
    }

    pub fn entries(&self) -> Vec<CachedBlob> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl McpBlobCache for MemoryBlobCache {
    fn store(
        &self,
        kind: BlobKind,
        filename_hint: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<String, String> {
        let filename = content_addressed_name(kind, filename_hint, mime_type, bytes);
        let path = format!("memory://{}/{filename}", kind.subdir());
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while entries.len() >= self.max_entries {
            entries.pop_front();
        }
        entries.push_back(CachedBlob {
            kind,
            filename,
            mime_type: mime_type.to_owned(),
            bytes: bytes.to_vec(),
            path: path.clone(),
        });
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_hints_are_sanitized_bounded_and_content_addressed() {
        assert_eq!(
            sanitize_filename_hint(
                "files://dir/report%20final.pdf?x=1",
                BlobKind::Document,
                "application/pdf"
            ),
            "report_final.pdf"
        );
        assert_eq!(
            sanitize_filename_hint("../../escape\x1b.sh", BlobKind::Document, "text/plain"),
            "escape_.sh"
        );
        assert_eq!(
            sanitize_filename_hint("", BlobKind::Image, "image/png"),
            "resource.png"
        );
        let long = format!("{}.txt", "a".repeat(400));
        let cleaned = sanitize_filename_hint(&long, BlobKind::Document, "text/plain");
        assert_eq!(cleaned.chars().count(), MAX_FILENAME_CHARS);
        assert!(cleaned.ends_with(".txt"));
        let first = content_addressed_name(BlobKind::Document, "a.txt", "text/plain", b"hello");
        let second = content_addressed_name(BlobKind::Document, "a.txt", "text/plain", b"hello");
        let other = content_addressed_name(BlobKind::Document, "a.txt", "text/plain", b"other");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.ends_with("_a.txt"));
        assert_eq!(first.len(), 16 + 1 + "a.txt".len());
    }

    #[test]
    fn file_cache_materializes_private_atomic_files_and_overwrites_same_content() {
        let root = tempfile::tempdir().unwrap();
        let cache = FileBlobCache::new(root.path());
        let first = cache
            .store(
                BlobKind::Document,
                "blob://data.bin",
                "application/octet-stream",
                b"hello",
            )
            .unwrap();
        let second = cache
            .store(
                BlobKind::Document,
                "blob://data.bin",
                "application/octet-stream",
                b"hello",
            )
            .unwrap();
        assert_eq!(first, second);
        let path = Path::new(&first);
        assert!(path.starts_with(root.path().join(CACHE_DOCUMENTS_SUBDIR)));
        assert_eq!(fs::read(path).unwrap(), b"hello");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(root.path().join("cache/documents"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let image = cache
            .store(BlobKind::Image, "shot", "image/png", b"\x89PNG")
            .unwrap();
        assert!(Path::new(&image).starts_with(root.path().join(CACHE_IMAGES_SUBDIR)));
        let audio = cache
            .store(BlobKind::Audio, "clip", "audio/wav", b"RIFF")
            .unwrap();
        assert!(Path::new(&audio).starts_with(root.path().join(CACHE_AUDIO_SUBDIR)));
        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(root.path().join(CACHE_DOCUMENTS_SUBDIR))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn memory_cache_is_bounded_and_content_addressed() {
        let cache = MemoryBlobCache::with_limit(2);
        assert!(cache.is_empty());
        cache
            .store(BlobKind::Document, "a.txt", "text/plain", b"one")
            .unwrap();
        cache
            .store(BlobKind::Document, "b.txt", "text/plain", b"two")
            .unwrap();
        cache
            .store(BlobKind::Document, "c.txt", "text/plain", b"three")
            .unwrap();
        assert_eq!(cache.len(), 2);
        let entries = cache.entries();
        assert!(
            entries[0].filename.ends_with("_b.txt"),
            "{:?}",
            entries[0].filename
        );
        assert_eq!(entries[1].bytes, b"three");
        assert!(entries[1].path.starts_with("memory://cache/documents/"));
    }
}
