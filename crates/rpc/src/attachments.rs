//! Prompt attachments and clipboard image RPCs (`clipboard.paste`, `image.attach`,
//! `image.attach_bytes`, `pdf.attach`, `file.attach`, `image.detach`, `input.detect_drop`).
//!
//! Mirrors the bounded staging rules of upstream `tui_gateway/methods_prompt.py` and
//! `prompt_attachments.py`: image magic sniffing, strict base64 decode with size caps, per-profile
//! `images/` + `attachments/` staging (workspace-relative `@file:` refs and `attachments.storage:
//! workspace`), collision-free exclusive writes that never follow planted symlinks, and an
//! injectable clipboard-image reader and PDF renderer seam. Queueing into a turn's model payload is
//! not exposed by the runtime turn input yet; attached images stay on the live session record.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Local;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_REQUIRED: i32 = 4015;
const E_NOT_FOUND: i32 = 4016;
const E_INVALID_DATA: i32 = 4017;
const E_TOO_LARGE: i32 = 4018;
const E_PAGE_CAP: i32 = 4019;
const E_WRITE: i32 = 5027;
const E_ATTACH_FAILED: i32 = 5028;

const IMAGE_MAX_BYTES: usize = 25 * 1024 * 1024;
const ATTACHMENT_MAX_BYTES: usize = 256 * 1024 * 1024;
const PDF_MAX_BYTES: usize = 50 * 1024 * 1024;
const PDF_MAX_PAGES: i64 = 25;

const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];

/// Result of reading the host clipboard image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardRead {
    NoImage,
    Image(Vec<u8>),
    Failed { has_image: bool },
}

/// Injectable host clipboard image reader (`clipboard.paste`). The default returns `NoImage`.
pub trait ClipboardImageSource: Send + Sync {
    fn read_png(&self) -> ClipboardRead;
}

/// Injectable PDF page renderer (`pdf.attach`). Implementations return `(page_number, png_bytes)`.
pub trait PdfRenderer: Send + Sync {
    fn available(&self) -> bool {
        true
    }

    fn render(
        &self,
        pdf_bytes: &[u8],
        filename: &str,
        first_page: i64,
        last_page: i64,
    ) -> Result<Vec<(u32, Vec<u8>)>, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NoClipboardImage;

impl ClipboardImageSource for NoClipboardImage {
    fn read_png(&self) -> ClipboardRead {
        ClipboardRead::NoImage
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemPdfRenderer;

impl PdfRenderer for SystemPdfRenderer {
    fn available(&self) -> bool {
        find_executable("pdftoppm").is_some()
    }

    fn render(
        &self,
        pdf_bytes: &[u8],
        _filename: &str,
        first_page: i64,
        last_page: i64,
    ) -> Result<Vec<(u32, Vec<u8>)>, String> {
        let temp = std::env::temp_dir().join(format!(
            "hermes_pdf_attach_{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&temp).map_err(|error| format!("create temp dir failed: {error}"))?;
        let input = temp.join("input.pdf");
        let result = (|| -> Result<Vec<(u32, Vec<u8>)>, String> {
            fs::write(&input, pdf_bytes).map_err(|error| format!("write PDF failed: {error}"))?;
            let prefix = temp.join("page");
            let output = Command::new("pdftoppm")
                .args([
                    "-png",
                    "-r",
                    "150",
                    "-f",
                    &first_page.to_string(),
                    "-l",
                    &last_page.to_string(),
                ])
                .arg(&input)
                .arg(&prefix)
                .output()
                .map_err(|error| format!("pdftoppm failed to start: {error}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                let combined = if stderr.trim().is_empty() {
                    stdout
                } else {
                    stderr
                };
                let tail = combined
                    .lines()
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                return Err(format!("pdftoppm failed: {tail}"));
            }
            let mut pages: Vec<(u32, Vec<u8>)> = Vec::new();
            let entries = fs::read_dir(&temp).map_err(|error| error.to_string())?;
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("page-") && name.ends_with(".png"))
                })
                .collect();
            files.sort();
            for file in files {
                let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let stem = name.trim_start_matches("page-").trim_end_matches(".png");
                let page = stem
                    .parse::<u32>()
                    .unwrap_or_else(|_| first_page.max(1) as u32 + pages.len() as u32);
                let bytes = fs::read(&file).map_err(|error| error.to_string())?;
                pages.push((page, bytes));
            }
            Ok(pages)
        })();
        let _ = fs::remove_dir_all(&temp);
        result
    }
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn too_large(label: &str, size: usize, max_bytes: usize) -> String {
    format!(
        "{label} too large ({size} bytes; cap is {} MB)",
        max_bytes / (1024 * 1024)
    )
}

fn decode_base64(
    raw: &str,
    mime_prefix: Option<&str>,
    max_bytes: usize,
    _label: &str,
) -> Result<Vec<u8>, DecodeError> {
    let mut cleaned = raw.trim().to_owned();
    if let Some((prefix, payload)) = cleaned.split_once(',') {
        let lower = prefix.to_ascii_lowercase();
        let matches_prefix = lower.starts_with("data:")
            && lower.contains(";base64")
            && mime_prefix.is_none_or(|mime| lower.starts_with(&format!("data:{mime}")));
        if matches_prefix {
            cleaned = payload.to_owned();
        } else if lower.starts_with("data:") {
            return Err(DecodeError::Invalid);
        }
    }
    let cleaned: String = cleaned.chars().filter(|ch| !ch.is_whitespace()).collect();
    let padding = cleaned.chars().rev().take_while(|ch| *ch == '=').count();
    if cleaned.len() > 4 * ((max_bytes + 2) / 3) {
        return Err(DecodeError::TooLarge(cleaned.len() * 3 / 4 - padding));
    }
    let bytes = BASE64
        .decode(cleaned.as_bytes())
        .map_err(|_| DecodeError::Invalid)?;
    if bytes.len() > max_bytes {
        return Err(DecodeError::TooLarge(bytes.len()));
    }
    Ok(bytes)
}

enum DecodeError {
    Invalid,
    TooLarge(usize),
}

fn decode_attach_payload(
    raw: &str,
    mime_prefix: &str,
    max_bytes: usize,
    label: &str,
    empty_msg: &str,
) -> Result<Vec<u8>, RpcError> {
    match decode_base64(raw, Some(mime_prefix), max_bytes, label) {
        Ok(bytes) if bytes.is_empty() => Err(RpcError::new(E_INVALID_DATA, empty_msg)),
        Ok(bytes) => Ok(bytes),
        Err(DecodeError::Invalid) => Err(RpcError::new(E_INVALID_DATA, "data is not valid base64")),
        Err(DecodeError::TooLarge(size)) => Err(RpcError::new(
            E_TOO_LARGE,
            too_large(label, size, max_bytes),
        )),
    }
}

fn image_extension(bytes: &[u8], filename: &str) -> String {
    if !filename.is_empty()
        && let Some(ext) = Path::new(filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| !ext.is_empty())
    {
        return format!(".{}", ext.to_ascii_lowercase());
    }
    let head = bytes.get(..16).unwrap_or(bytes);
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png".to_owned()
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        ".jpg".to_owned()
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        ".gif".to_owned()
    } else if head.starts_with(b"BM") {
        ".bmp".to_owned()
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        ".webp".to_owned()
    } else {
        ".png".to_owned()
    }
}

fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return Some((width, height));
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
        let height = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
        return Some((width, height));
    }
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let width = i32::from_le_bytes(bytes[18..22].try_into().ok()?).unsigned_abs();
        let height = i32::from_le_bytes(bytes[22..26].try_into().ok()?).unsigned_abs();
        return Some((width, height));
    }
    None
}

fn image_meta(path: &Path, bytes: &[u8]) -> Value {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut meta = Map::new();
    meta.insert("name".to_owned(), json!(name));
    if let Some((width, height)) = image_dimensions(bytes) {
        let tiles = ((width + 511) / 512).max(1) as u64 * ((height + 511) / 512).max(1) as u64;
        meta.insert("width".to_owned(), json!(width));
        meta.insert("height".to_owned(), json!(height));
        meta.insert("token_estimate".to_owned(), json!(tiles * 85));
    }
    Value::Object(meta)
}

fn expand_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = home_dir()
    {
        return home;
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn resolve_existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = expand_path(raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    candidate
        .is_file()
        .then(|| candidate.canonicalize().unwrap_or(candidate))
}

/// Resolve a path possibly followed by remainder text (`/tmp/a b.png describe this`).
fn resolve_with_remainder(raw: &str, cwd: &Path) -> (Option<PathBuf>, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }
    if let Some(path) = resolve_existing(trimmed, cwd) {
        return (Some(path), String::new());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    for take in (1..parts.len()).rev() {
        let candidate = parts[..=take].join(" ");
        if let Some(path) = resolve_existing(&candidate, cwd) {
            let remainder = parts[take + 1..].join(" ");
            return (Some(path), remainder);
        }
    }
    (None, String::new())
}

fn sanitize_name(name: &str) -> String {
    let base = Path::new(name.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    let cleaned: String = base
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "attachment".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn images_dir(profile_root: &Path) -> PathBuf {
    profile_root.join("images")
}

fn create_private_file(dir: &Path, prefix: &str, ext: &str) -> std::io::Result<(PathBuf, File)> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    for _ in 0..8 {
        let name = format!(
            "{}_{}{}",
            prefix,
            &uuid::Uuid::new_v4().simple().to_string()[..12],
            ext
        );
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate attachment filename",
    ))
}

fn write_image(
    profile_root: &Path,
    bytes: &[u8],
    ext: &str,
    prefix: &str,
) -> Result<PathBuf, RpcError> {
    let (path, mut file) = create_private_file(&images_dir(profile_root), prefix, ext)
        .map_err(|error| RpcError::new(E_WRITE, format!("failed to stage image: {error}")))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&path);
        return Err(RpcError::new(
            E_WRITE,
            format!("failed to stage image: {error}"),
        ));
    }
    Ok(path)
}

fn attached_image_result(
    images: &[String],
    path: &Path,
    bytes: &[u8],
    extra: Map<String, Value>,
) -> Value {
    let mut result = Map::new();
    result.insert("attached".to_owned(), json!(true));
    result.insert(
        "path".to_owned(),
        json!(path.to_string_lossy().into_owned()),
    );
    result.insert("count".to_owned(), json!(images.len()));
    if let Value::Object(meta) = image_meta(path, bytes) {
        for (key, value) in meta {
            result.insert(key, value);
        }
    }
    for (key, value) in extra {
        result.insert(key, value);
    }
    Value::Object(result)
}

pub(crate) fn clipboard_paste(
    profile_root: &Path,
    images: &mut Vec<String>,
    source: Option<&dyn ClipboardImageSource>,
) -> Result<Value, RpcError> {
    let default_source = NoClipboardImage;
    let source = source.unwrap_or(&default_source);
    match source.read_png() {
        ClipboardRead::NoImage => Ok(json!({
            "attached": false,
            "message": "No image found in clipboard",
        })),
        ClipboardRead::Failed { has_image } => Ok(json!({
            "attached": false,
            "message": if has_image {
                "Clipboard has image but extraction failed"
            } else {
                "No image found in clipboard"
            },
        })),
        ClipboardRead::Image(bytes) => {
            let stamp = Local::now().format("%Y%m%d_%H%M%S");
            let ext = image_extension(&bytes, "");
            let (path, mut file) =
                create_private_file(&images_dir(profile_root), &format!("clip_{stamp}"), &ext)
                    .map_err(|error| RpcError::new(E_WRITE, format!("write failed: {error}")))?;
            if let Err(error) = file.write_all(&bytes).and_then(|()| file.flush()) {
                let _ = fs::remove_file(&path);
                return Err(RpcError::new(E_WRITE, format!("write failed: {error}")));
            }
            let value = path.to_string_lossy().into_owned();
            images.push(value);
            Ok(attached_image_result(images, &path, &bytes, Map::new()))
        }
    }
}

pub(crate) fn image_attach(
    _profile_root: &Path,
    cwd: &Path,
    params: &Map<String, Value>,
    images: &mut Vec<String>,
) -> Result<Value, RpcError> {
    let raw = param_string(params, "path");
    if raw.is_empty() {
        return Err(RpcError::new(E_REQUIRED, "path required"));
    }
    let (resolved, remainder) = resolve_with_remainder(&raw, cwd);
    let Some(path) = resolved else {
        let token = raw.split_whitespace().next().unwrap_or_default();
        return Err(RpcError::new(
            E_NOT_FOUND,
            format!("image not found: {token}"),
        ));
    };
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default();
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        return Err(RpcError::new(
            E_NOT_FOUND,
            format!("unsupported image: {name}"),
        ));
    }
    let bytes = fs::read(&path).map_err(|error| RpcError::new(E_WRITE, error.to_string()))?;
    let path_text = path.to_string_lossy().into_owned();
    images.push(path_text);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let text = if remainder.is_empty() {
        format!("[User attached image: {name}]")
    } else {
        remainder.clone()
    };
    let mut extra = Map::new();
    extra.insert("remainder".to_owned(), json!(remainder));
    extra.insert("text".to_owned(), json!(text));
    Ok(attached_image_result(images, &path, &bytes, extra))
}

pub(crate) fn image_attach_bytes(
    profile_root: &Path,
    params: &Map<String, Value>,
    images: &mut Vec<String>,
) -> Result<Value, RpcError> {
    let raw = params
        .get("content_base64")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            params
                .get("data")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .ok_or_else(|| RpcError::new(E_REQUIRED, "content_base64 required"))?;
    let bytes = decode_attach_payload(raw, "image/", IMAGE_MAX_BYTES, "image", "image is empty")?;
    let filename = params
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let hint = params
        .get("ext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_owned()
            } else {
                format!(".{ext}")
            }
        });
    let effective_name = if !filename.is_empty() {
        filename.to_owned()
    } else if let Some(hint) = hint {
        format!("x{hint}")
    } else {
        String::new()
    };
    let ext = image_extension(&bytes, &effective_name);
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(RpcError::new(
            E_NOT_FOUND,
            format!("unsupported image extension: {ext}"),
        ));
    }
    let path = write_image(profile_root, &bytes, &ext, "upload")?;
    let path_text = path.to_string_lossy().into_owned();
    images.push(path_text);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut extra = Map::new();
    extra.insert("remainder".to_owned(), json!(""));
    extra.insert(
        "text".to_owned(),
        json!(format!("[User attached image: {name}]")),
    );
    extra.insert("bytes".to_owned(), json!(bytes.len()));
    Ok(attached_image_result(images, &path, &bytes, extra))
}

pub(crate) fn pdf_attach(
    profile_root: &Path,
    cwd: &Path,
    params: &Map<String, Value>,
    images: &mut Vec<String>,
    renderer: Option<&dyn PdfRenderer>,
) -> Result<Value, RpcError> {
    let default_renderer = SystemPdfRenderer;
    let renderer = renderer.unwrap_or(&default_renderer);
    if !renderer.available() {
        return Err(RpcError::new(
            E_ATTACH_FAILED,
            "pdftoppm not installed (poppler-utils package required)",
        ));
    }
    let raw_path = param_string(params, "path");
    let raw_b64 = params
        .get("content_base64")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            params
                .get("data")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_default();
    if raw_path.is_empty() && raw_b64.is_empty() {
        return Err(RpcError::new(E_REQUIRED, "path or content_base64 required"));
    }
    let (pdf_bytes, display_name) = if !raw_b64.is_empty() {
        let bytes = decode_attach_payload(
            raw_b64,
            "application/pdf",
            PDF_MAX_BYTES,
            "PDF",
            "decoded PDF is empty",
        )?;
        if !bytes.starts_with(b"%PDF-") {
            return Err(RpcError::new(
                E_INVALID_DATA,
                "payload is not a PDF (missing %PDF- magic bytes)",
            ));
        }
        let name = params
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("uploaded.pdf")
            .to_owned();
        (bytes, name)
    } else {
        let resolved = resolve_existing(&raw_path, cwd)
            .or_else(|| {
                let expanded = expand_path(&raw_path);
                let candidate = if expanded.is_absolute() {
                    expanded
                } else {
                    cwd.join(expanded)
                };
                candidate.is_file().then_some(candidate)
            })
            .ok_or_else(|| RpcError::new(E_NOT_FOUND, format!("PDF not found: {raw_path}")))?;
        let name = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if resolved
            .extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("pdf"))
        {
            return Err(RpcError::new(E_NOT_FOUND, format!("not a PDF: {name}")));
        }
        let metadata = fs::metadata(&resolved)
            .map_err(|error| RpcError::new(E_NOT_FOUND, error.to_string()))?;
        if metadata.len() > PDF_MAX_BYTES as u64 {
            return Err(RpcError::new(
                E_TOO_LARGE,
                too_large("PDF", metadata.len() as usize, PDF_MAX_BYTES),
            ));
        }
        let bytes = fs::read(&resolved)
            .map_err(|error| RpcError::new(E_ATTACH_FAILED, error.to_string()))?;
        (bytes, name)
    };
    let parse_page =
        |key: &str| -> Result<Option<i64>, RpcError> {
            match params.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| {
                    RpcError::new(E_REQUIRED, "first_page/last_page must be integers")
                }),
                Some(Value::String(text)) => text.trim().parse::<i64>().map(Some).map_err(|_| {
                    RpcError::new(E_REQUIRED, "first_page/last_page must be integers")
                }),
                _ => Err(RpcError::new(
                    E_REQUIRED,
                    "first_page/last_page must be integers",
                )),
            }
        };
    let first_page = parse_page("first_page")?.unwrap_or(1);
    let last_page = parse_page("last_page")?.unwrap_or(first_page + PDF_MAX_PAGES - 1);
    if first_page < 1 {
        return Err(RpcError::new(E_REQUIRED, "first_page must be >= 1"));
    }
    if last_page < first_page {
        return Err(RpcError::new(E_REQUIRED, "last_page must be >= first_page"));
    }
    if last_page - first_page + 1 > PDF_MAX_PAGES {
        return Err(RpcError::new(
            E_PAGE_CAP,
            format!("page range exceeds cap of {PDF_MAX_PAGES} pages per attach call"),
        ));
    }
    let mut rendered = renderer
        .render(&pdf_bytes, &display_name, first_page, last_page)
        .map_err(|error| RpcError::new(E_ATTACH_FAILED, error))?;
    if rendered.is_empty() {
        return Err(RpcError::new(
            E_ATTACH_FAILED,
            "pdftoppm produced no pages (corrupt PDF?)",
        ));
    }
    rendered.sort_by_key(|(page, _)| *page);
    let mut pages = Vec::new();
    for (page, bytes) in rendered {
        let path = write_image(profile_root, &bytes, ".png", &format!("pdf_p{page}"))?;
        images.push(path.to_string_lossy().into_owned());
        let mut fields = Map::new();
        if let Value::Object(meta) = image_meta(&path, &bytes) {
            fields.extend(meta);
        }
        let mut page_row = Map::new();
        page_row.insert(
            "path".to_owned(),
            json!(path.to_string_lossy().into_owned()),
        );
        page_row.insert("page".to_owned(), json!(page));
        for (key, value) in fields {
            page_row.insert(key, value);
        }
        pages.push(Value::Object(page_row));
    }
    let attached_pages = pages.len();
    Ok(json!({
        "attached": true,
        "filename": display_name,
        "pages_attached": attached_pages,
        "pages": pages,
        "count": images.len(),
        "text": format!(
            "[User attached PDF: {} ({} page(s))]",
            display_name, attached_pages
        ),
    }))
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        if candidate.with_extension("exe").is_file() {
            return Some(candidate.with_extension("exe"));
        }
    }
    None
}

fn format_ref_value(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || "()[]{}<>\"'`".contains(ch));
    if !needs_quote {
        return value.to_owned();
    }
    for quote in ['`', '"', '\''] {
        if !value.contains(quote) {
            return format!("{quote}{value}{quote}");
        }
    }
    value.to_owned()
}

fn profile_attachments_workspace(profile_root: &Path, workspace: &Path) -> Option<PathBuf> {
    let storage = crate::settings::get_value(profile_root, "attachments.storage")
        .and_then(|value| value.as_str().map(str::trim).map(str::to_ascii_lowercase));
    if storage.as_deref() != Some("workspace") {
        return None;
    }
    workspace
        .is_dir()
        .then(|| workspace.join(".hermes").join("attachments"))
}

fn attachment_ref_path(workspace: &Path, target: &Path) -> String {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    match target.strip_prefix(&workspace) {
        Ok(relative) => relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => target.to_string_lossy().into_owned(),
    }
}

fn allocate_copy_target(root: &Path, filename: &str) -> Result<(PathBuf, File), String> {
    fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let filename = sanitize_name(filename);
    let path = Path::new(&filename);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("attachment");
    let suffix = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let mut counter = 1;
    loop {
        let candidate = if counter == 1 {
            filename.clone()
        } else {
            format!("{stem}-{counter}{suffix}")
        };
        let target = root.join(candidate);
        if fs::symlink_metadata(&target).is_ok() {
            counter += 1;
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(file) => return Ok((target, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                counter += 1;
                continue;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub(crate) fn file_attach(
    profile_root: &Path,
    cwd: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let raw_path = param_string(params, "path");
    let data_url = param_string(params, "data_url");
    let name = param_string(params, "name");
    if params
        .get("staged_upload")
        .is_some_and(|value| !value.is_null())
    {
        return Err(RpcError::new(
            E_ATTACH_FAILED,
            "staged uploads are not available in this profile",
        ));
    }
    if raw_path.is_empty() && data_url.is_empty() {
        return Err(RpcError::new(E_REQUIRED, "path or data_url required"));
    }
    let workspace = if cwd.trim().is_empty() {
        profile_root.to_path_buf()
    } else {
        expand_path(cwd)
    };
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| normalize_path_buf(&workspace));
    let resolved = if raw_path.is_empty() {
        None
    } else {
        resolve_existing(&raw_path, &workspace)
    };
    let (source_path, payload, filename, uploaded_always) = if let Some(resolved) = resolved {
        (
            Some(resolved.clone()),
            None,
            resolved
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned(),
            false,
        )
    } else if !data_url.is_empty() {
        let bytes = match decode_base64(&data_url, None, ATTACHMENT_MAX_BYTES, "attachment") {
            Ok(bytes) => bytes,
            Err(DecodeError::Invalid) => {
                return Err(RpcError::new(E_ATTACH_FAILED, "invalid data_url payload"));
            }
            Err(DecodeError::TooLarge(size)) => {
                return Err(RpcError::new(
                    E_TOO_LARGE,
                    too_large("attachment", size, ATTACHMENT_MAX_BYTES),
                ));
            }
        };
        let suggested = if !name.is_empty() {
            name
        } else {
            raw_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("attachment")
                .to_owned()
        };
        (None, Some(bytes), sanitize_name(&suggested), true)
    } else {
        return Err(RpcError::new(
            E_ATTACH_FAILED,
            "file not found on gateway and no data_url provided",
        ));
    };

    if let Some(source) = source_path.as_ref() {
        let inside_workspace = source.starts_with(&workspace);
        if inside_workspace && !uploaded_always {
            let ref_path = attachment_ref_path(&workspace, source);
            let ref_text = format!("@file:{}", format_ref_value(&ref_path));
            return Ok(json!({
                "attached": true,
                "name": source.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
                "path": source.to_string_lossy().into_owned(),
                "ref_path": ref_path,
                "ref_text": ref_text,
                "uploaded": false,
            }));
        }
    }

    let root = profile_attachments_workspace(profile_root, &workspace)
        .unwrap_or_else(|| profile_root.join("attachments"));
    let (target, mut file) = allocate_copy_target(&root, &filename)
        .map_err(|error| RpcError::new(E_ATTACH_FAILED, error))?;
    let write_result = (|| -> Result<(), String> {
        if let Some(bytes) = payload.as_ref() {
            file.write_all(bytes).map_err(|error| error.to_string())?;
            file.flush().map_err(|error| error.to_string())?;
        } else if let Some(source) = source_path.as_ref() {
            let mut input = File::open(source).map_err(|error| error.to_string())?;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = input.read(&mut buffer).map_err(|error| error.to_string())?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read])
                    .map_err(|error| error.to_string())?;
            }
            file.flush().map_err(|error| error.to_string())?;
        }
        Ok(())
    })();
    if let Err(error) = write_result {
        drop(file);
        let _ = fs::remove_file(&target);
        return Err(RpcError::new(E_ATTACH_FAILED, error));
    }
    let stored = target.canonicalize().unwrap_or(target);
    let ref_path = attachment_ref_path(&workspace, &stored);
    let ref_text = format!("@file:{}", format_ref_value(&ref_path));
    Ok(json!({
        "attached": true,
        "name": stored.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
        "path": stored.to_string_lossy().into_owned(),
        "ref_path": ref_path,
        "ref_text": ref_text,
        "uploaded": true,
    }))
}

pub(crate) fn image_detach(
    params: &Map<String, Value>,
    images: &mut Vec<String>,
) -> Result<Value, RpcError> {
    let raw = param_string(params, "path");
    if raw.is_empty() {
        return Err(RpcError::new(E_REQUIRED, "path required"));
    }
    let before = images.len();
    images.retain(|path| path != &raw);
    Ok(json!({
        "detached": images.len() != before,
        "count": images.len(),
    }))
}

pub(crate) fn input_detect_drop(
    _profile_root: &Path,
    cwd: &Path,
    params: &Map<String, Value>,
    images: &mut Vec<String>,
) -> Result<Value, RpcError> {
    let text = param_string(params, "text");
    if text.is_empty() {
        return Ok(json!({"matched": false}));
    }
    let (resolved, remainder) = resolve_with_remainder(&text, cwd);
    let Some(path) = resolved else {
        return Ok(json!({"matched": false}));
    };
    let path_text = path.to_string_lossy().into_owned();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        images.push(path_text.clone());
        let bytes = fs::read(&path).unwrap_or_default();
        let mut result = Map::new();
        result.insert("matched".to_owned(), json!(true));
        result.insert("is_image".to_owned(), json!(true));
        result.insert("path".to_owned(), json!(path_text));
        result.insert("count".to_owned(), json!(images.len()));
        result.insert(
            "text".to_owned(),
            json!(if remainder.is_empty() {
                format!("[User attached image: {name}]")
            } else {
                remainder.clone()
            }),
        );
        if let Value::Object(meta) = image_meta(&path, &bytes) {
            for (key, value) in meta {
                result.insert(key, value);
            }
        }
        return Ok(Value::Object(result));
    }
    let text = if remainder.is_empty() {
        format!("[User attached file: {path_text}]")
    } else {
        format!("[User attached file: {path_text}]\n{remainder}")
    };
    Ok(json!({
        "matched": true,
        "is_image": false,
        "path": path_text,
        "name": name,
        "text": text,
    }))
}

fn normalize_path_buf(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}
