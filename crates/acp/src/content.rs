//! ACP prompt content blocks -> normalized text / OpenAI-compatible user content.
//!
//! Ported from upstream `acp_adapter/content.py` and the gateway staging boundary
//! (`acp_adapter/gateway_media.py`): images are sniffed from their bytes (the client's declared
//! MIME never chooses a type), unsupported/size-capped images degrade to an explicit text note
//! instead of rejecting the whole prompt, malformed blocks/base64 and oversize payloads are
//! rejected with invalid-params errors, and file resources stay bounded by the 512 KiB cap.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use crate::protocol::acp_invalid_params;

pub const MAX_PROMPT_BLOCKS: usize = 64;
pub const MAX_ATTACHMENTS: usize = 20;
pub const MAX_ACP_RESOURCE_BYTES: usize = 512 * 1024;
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PROMPT_TEXT_BYTES: usize = 4 * 1024 * 1024;

const TEXT_RESOURCE_MIMES: &[&str] = &[
    "application/json",
    "application/javascript",
    "application/typescript",
    "application/xml",
    "application/x-yaml",
    "application/yaml",
    "application/toml",
    "application/sql",
];

#[derive(Clone, Debug, PartialEq)]
pub enum PromptBlock {
    Text {
        text: String,
    },
    Image {
        data: Option<String>,
        uri: Option<String>,
        mime_type: Option<String>,
    },
    ResourceLink {
        uri: String,
        name: Option<String>,
        title: Option<String>,
        mime_type: Option<String>,
    },
    EmbeddedResource {
        uri: String,
        mime_type: Option<String>,
        text: Option<String>,
        blob: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ContentPart {
    Text(String),
    ImageUrl {
        url: String,
        display: String,
        mime_type: String,
        bytes: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteImageRef {
    pub uri: String,
    pub display: String,
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedPrompt {
    /// Flattened text handed to the native text-only turn loop.
    pub text: String,
    /// Ordered OpenAI-compatible parts (text + image data URLs).
    pub parts: Vec<ContentPart>,
    /// True when the prompt contained only text blocks.
    pub text_only: bool,
    /// Number of valid image parts attached.
    pub attachments: usize,
    /// Remote http(s) image references eligible for SSRF-guarded staging.
    pub remote_images: Vec<RemoteImageRef>,
}

impl NormalizedPrompt {
    /// OpenAI-compatible user content: a bare string for pure text, else a part array.
    pub fn openai_content(&self) -> Value {
        if self
            .parts
            .iter()
            .all(|part| matches!(part, ContentPart::Text(_)))
        {
            let text = self
                .parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text(text) => Some(text.as_str()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Value::String(text);
        }
        let mut parts = Vec::new();
        for part in &self.parts {
            match part {
                ContentPart::Text(text) => {
                    if !text.is_empty() {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                }
                ContentPart::ImageUrl { url, .. } => {
                    parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
                }
            }
        }
        Value::Array(parts)
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty() || (self.text.trim().is_empty() && self.attachments == 0)
    }
}

fn attr(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, crate::protocol::RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_owned()).filter(|v| !v.is_empty())),
        Some(_) => Err(acp_invalid_params(format!(
            "invalid prompt block: {key} must be a string"
        ))),
    }
}

fn attr_alias(
    object: &serde_json::Map<String, Value>,
    camel: &str,
    snake: &str,
) -> Result<Option<String>, crate::protocol::RpcError> {
    match attr(object, camel)? {
        Some(value) => Ok(Some(value)),
        None => attr(object, snake),
    }
}

/// Parse the wire `prompt` array with strict structural validation.
pub fn parse_prompt_blocks(prompt: &Value) -> Result<Vec<PromptBlock>, crate::protocol::RpcError> {
    let Some(blocks) = prompt.as_array() else {
        return Err(acp_invalid_params(
            "invalid params: prompt must be an array of content blocks",
        ));
    };
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    if blocks.len() > MAX_PROMPT_BLOCKS {
        return Err(acp_invalid_params(format!(
            "invalid params: prompt has {} blocks, maximum is {MAX_PROMPT_BLOCKS}",
            blocks.len()
        )));
    }
    let mut parsed = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(object) = block.as_object() else {
            return Err(acp_invalid_params(
                "invalid prompt block: expected an object",
            ));
        };
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let block = match kind {
            "text" => {
                let text = object
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        acp_invalid_params("invalid prompt block: text block requires text")
                    })?
                    .to_owned();
                if text.len() > MAX_PROMPT_TEXT_BYTES {
                    return Err(acp_invalid_params(format!(
                        "invalid prompt block: text exceeds {MAX_PROMPT_TEXT_BYTES} bytes"
                    )));
                }
                PromptBlock::Text { text }
            }
            "image" => PromptBlock::Image {
                data: attr(object, "data")?,
                uri: attr(object, "uri")?,
                mime_type: attr_alias(object, "mimeType", "mime_type")?,
            },
            "resource_link" => PromptBlock::ResourceLink {
                uri: attr(object, "uri")?.ok_or_else(|| {
                    acp_invalid_params("invalid prompt block: resource_link requires uri")
                })?,
                name: attr(object, "name")?,
                title: attr(object, "title")?,
                mime_type: attr_alias(object, "mimeType", "mime_type")?,
            },
            "resource" => {
                let Some(resource) = object.get("resource").and_then(Value::as_object) else {
                    return Err(acp_invalid_params(
                        "invalid prompt block: resource block requires a resource object",
                    ));
                };
                PromptBlock::EmbeddedResource {
                    uri: attr(resource, "uri")?.unwrap_or_default(),
                    mime_type: attr_alias(resource, "mimeType", "mime_type")?,
                    text: attr(resource, "text")?,
                    blob: attr(resource, "blob")?,
                }
            }
            other => {
                return Err(acp_invalid_params(format!(
                    "invalid prompt block: unsupported content block type '{other}'"
                )));
            }
        };
        parsed.push(block);
    }
    Ok(parsed)
}

fn mime_main(mime_type: Option<&str>) -> String {
    mime_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn is_text_resource(mime_type: Option<&str>) -> bool {
    let mime = mime_main(mime_type);
    mime.starts_with("text/") || TEXT_RESOURCE_MIMES.contains(&mime.as_str())
}

fn is_image_resource(mime_type: Option<&str>) -> bool {
    mime_main(mime_type).starts_with("image/")
}

fn image_suffix_mime(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("bmp") => Some("image/bmp"),
        Some("svg") => Some("image/svg+xml"),
        _ => None,
    }
}

/// Sniff the authoritative image type from the bytes (png/jpeg/gif/webp only).
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            out.push((high << 4) | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Resolve a local `file://` URI or bare path; returns `Ok(None)` for non-file URIs.
///
/// Handles Windows drive forms (`C:\...`, `file:///C:/...`) on every host (non-Windows maps them
/// to `/mnt/<drive>/...` like upstream's WSL bridge) and rejects non-local file authorities.
pub fn path_from_file_uri(uri: &str) -> Option<PathBuf> {
    let raw = uri.trim();
    if raw.is_empty() {
        return None;
    }
    // A bare Windows drive path would otherwise look like a URI scheme.
    let windows_drive = raw.len() >= 3
        && raw.as_bytes()[0].is_ascii_alphabetic()
        && raw.as_bytes()[1] == b':'
        && matches!(raw.as_bytes()[2], b'/' | b'\\');
    if windows_drive {
        return Some(windows_or_wsl_path(raw));
    }
    if let Some(rest) = raw.strip_prefix("file://") {
        let (authority, path_text) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            return None;
        }
        let decoded = percent_decode(path_text);
        let path_text = decoded.as_str();
        if is_drive_absolute(path_text) {
            return Some(windows_or_wsl_path(path_text.trim_start_matches('/')));
        }
        return Some(PathBuf::from(if path_text.is_empty() {
            "/"
        } else {
            path_text
        }));
    }
    if let Some(rest) = raw.strip_prefix("file:") {
        let decoded = percent_decode(rest);
        if is_drive_absolute(&decoded) {
            return Some(windows_or_wsl_path(decoded.trim_start_matches('/')));
        }
        return Some(PathBuf::from(decoded));
    }
    if let Some((scheme, _)) = raw.split_once(':')
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !raw.starts_with('/')
        && !raw.starts_with('.')
    {
        // Other URI scheme (https:, data:, ...), not a local path.
        return None;
    }
    Some(PathBuf::from(percent_decode(raw)))
}

fn is_drive_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

fn windows_or_wsl_path(raw: &str) -> PathBuf {
    let normalized = raw.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = normalized[2..].trim_start_matches('/').to_owned();
        if cfg!(windows) {
            return PathBuf::from(format!(
                "{}:/{}",
                (bytes[0] as char).to_ascii_uppercase(),
                rest
            ));
        }
        return Path::new("/mnt").join(drive.to_string()).join(rest);
    }
    PathBuf::from(normalized)
}

fn resource_display_name(uri: &str, name: Option<&str>, title: Option<&str>) -> String {
    let name = name.unwrap_or_default().trim();
    let title = title.unwrap_or_default().trim();
    if !title.is_empty() && !name.is_empty() && title != name {
        return format!("{title} ({name})");
    }
    if !title.is_empty() || !name.is_empty() {
        return if title.is_empty() { name } else { title }.to_owned();
    }
    if let Some(path) = path_from_file_uri(uri)
        && let Some(file_name) = path.file_name().and_then(|name| name.to_str())
        && !file_name.is_empty()
    {
        return file_name.to_owned();
    }
    let trimmed = uri.trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(if uri.is_empty() { "resource" } else { uri })
        .to_owned()
}

fn format_resource_text(
    uri: &str,
    body: &str,
    name: Option<&str>,
    title: Option<&str>,
    note: Option<&str>,
) -> String {
    let display = resource_display_name(uri, name, title);
    let mut header = format!("[Attached file: {display}]");
    if let Some(note) = note {
        header.push_str(&format!(" ({note})"));
    }
    format!("{header}\nURI: {uri}\n\n{body}")
}

fn decode_text_bytes(data: &[u8], mime_type: Option<&str>) -> Option<String> {
    if data.contains(&0) && !is_text_resource(mime_type) {
        return None;
    }
    let bytes = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some(text.to_owned());
    }
    // Latin-1 fallback matches upstream's final `latin-1` decode.
    Some(data.iter().map(|byte| *byte as char).collect())
}

fn image_part(_uri: &str, display: &str, data: &[u8], mime: &str) -> ContentPart {
    let url = format!("data:{mime};base64,{}", BASE64.encode(data));
    ContentPart::ImageUrl {
        url,
        display: display.to_owned(),
        mime_type: mime.to_owned(),
        bytes: data.len(),
    }
}

fn image_header(uri: &str, display: &str) -> String {
    if uri.is_empty() {
        format!("[Attached image: {display}]")
    } else {
        format!("[Attached image: {display}]\nURI: {uri}")
    }
}

struct Builder {
    parts: Vec<ContentPart>,
    text_parts: Vec<String>,
    attachments: usize,
    remote_images: Vec<RemoteImageRef>,
}

impl Builder {
    fn new() -> Self {
        Self {
            parts: Vec::new(),
            text_parts: Vec::new(),
            attachments: 0,
            remote_images: Vec::new(),
        }
    }

    fn push_text(&mut self, text: String) {
        self.text_parts.push(text.clone());
        self.parts.push(ContentPart::Text(text));
    }

    fn push_remote_image(&mut self, uri: &str, mime_type: Option<&str>) {
        let header = format!("[Image attached: {uri}]");
        self.text_parts.push(header.clone());
        self.parts.push(ContentPart::Text(header));
        self.remote_images.push(RemoteImageRef {
            uri: uri.to_owned(),
            display: uri.to_owned(),
            mime_type: mime_type.map(str::to_owned),
        });
    }

    fn push_image(
        &mut self,
        uri: &str,
        display: &str,
        data: &[u8],
        mime: &str,
        include_header_part: bool,
    ) {
        self.attachments += 1;
        let header = image_header(uri, display);
        self.text_parts.push(header.clone());
        if include_header_part {
            self.parts.push(ContentPart::Text(header));
        }
        self.parts.push(image_part(uri, display, data, mime));
    }

    fn add_image_bytes(
        &mut self,
        uri: &str,
        display: &str,
        data: &[u8],
        declared_mime: Option<&str>,
    ) {
        if data.len() > MAX_IMAGE_BYTES {
            self.push_text(format!(
                "[Image omitted: image is {} bytes, cap={MAX_IMAGE_BYTES}]",
                data.len()
            ));
            return;
        }
        let sniffed = sniff_image_mime(data);
        let mime = match sniffed {
            Some(mime) => mime,
            None => {
                // An explicit supported MIME on a synthetic/opaque image block is kept for
                // OpenAI-compatible providers; unsupported declared types still degrade.
                match declared_mime.map(|mime| mime_main(Some(mime))) {
                    Some(mime)
                        if matches!(
                            mime.as_str(),
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        ) =>
                    {
                        // Leak-free static selection below.
                        if mime == "image/png" {
                            "image/png"
                        } else if mime == "image/jpeg" {
                            "image/jpeg"
                        } else if mime == "image/gif" {
                            "image/gif"
                        } else {
                            "image/webp"
                        }
                    }
                    _ => {
                        self.push_text("[Image omitted: unsupported image format]".to_owned());
                        return;
                    }
                }
            }
        };
        if self.attachments >= MAX_ATTACHMENTS {
            self.push_text("[Image omitted: too many attachments]".to_owned());
            return;
        }
        self.push_image(uri, display, data, mime, false);
    }
}

fn resource_link_parts(
    builder: &mut Builder,
    uri: &str,
    name: Option<&str>,
    title: Option<&str>,
    mime_type: Option<&str>,
    cwd: Option<&Path>,
) {
    let Some(mut path) = path_from_file_uri(uri) else {
        builder.push_text(format_resource_text(
            uri,
            "[Resource link only; Hermes cannot read non-file ACP resource URIs directly.]",
            name,
            title,
            None,
        ));
        return;
    };
    if path.is_relative()
        && let Some(cwd) = cwd
    {
        path = cwd.join(path);
    }
    let ident_mime = mime_type.map(str::to_owned);
    let image_mime = if is_image_resource(mime_type) {
        mime_type.map(str::to_owned)
    } else {
        image_suffix_mime(&path).map(str::to_owned)
    };
    if image_mime
        .as_deref()
        .is_some_and(|mime| is_image_resource(Some(mime)))
    {
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() > MAX_ACP_RESOURCE_BYTES as u64 => {
                builder.push_text(format_resource_text(
                    uri,
                    &format!(
                        "[Image too large to inline: {} bytes, cap={MAX_ACP_RESOURCE_BYTES}]",
                        metadata.len()
                    ),
                    name,
                    title,
                    None,
                ));
            }
            Ok(_) => match std::fs::read(&path) {
                Ok(data) => {
                    if data.len() > MAX_ACP_RESOURCE_BYTES {
                        builder.push_text(format_resource_text(
                            uri,
                            &format!(
                                "[Image too large to inline: {} bytes, cap={MAX_ACP_RESOURCE_BYTES}]",
                                data.len()
                            ),
                            name,
                            title,
                            None,
                        ));
                    } else if let Some(sniffed) = sniff_image_mime(&data) {
                        let display = resource_display_name(uri, name, title);
                        builder.push_image(uri, &display, &data, sniffed, true);
                    } else {
                        builder.push_text(format_resource_text(
                            uri,
                            "[Image omitted: unsupported image format]",
                            name,
                            title,
                            None,
                        ));
                    }
                }
                Err(error) => builder.push_text(format_resource_text(
                    uri,
                    &format!("[Could not read attached image: {error}]"),
                    name,
                    title,
                    None,
                )),
            },
            Err(error) => builder.push_text(format_resource_text(
                uri,
                &format!("[Could not read attached image: {error}]"),
                name,
                title,
                None,
            )),
        }
        return;
    }
    match std::fs::metadata(&path) {
        Ok(metadata) => {
            let size = metadata.len();
            let read_len = usize::try_from(size.min(MAX_ACP_RESOURCE_BYTES as u64)).unwrap_or(0);
            match std::fs::read(&path) {
                Ok(mut data) => {
                    data.truncate(read_len);
                    match decode_text_bytes(&data, ident_mime.as_deref()) {
                        Some(text) => {
                            let note = (size > MAX_ACP_RESOURCE_BYTES as u64).then(|| {
                                format!("truncated to {MAX_ACP_RESOURCE_BYTES} of {size} bytes")
                            });
                            builder.push_text(format_resource_text(
                                uri,
                                &text,
                                name,
                                title,
                                note.as_deref(),
                            ));
                        }
                        None => builder.push_text(format_resource_text(
                            uri,
                            &format!(
                                "[Binary file omitted: {size} bytes, mime={}]",
                                ident_mime.as_deref().unwrap_or("unknown")
                            ),
                            name,
                            title,
                            None,
                        )),
                    }
                }
                Err(error) => builder.push_text(format_resource_text(
                    uri,
                    &format!("[Could not read attached file: {error}]"),
                    name,
                    title,
                    None,
                )),
            }
        }
        Err(error) => builder.push_text(format_resource_text(
            uri,
            &format!("[Could not read attached file: {error}]"),
            name,
            title,
            None,
        )),
    }
}

fn embedded_resource_parts(
    builder: &mut Builder,
    uri: &str,
    mime_type: Option<&str>,
    text: Option<&str>,
    blob: Option<&str>,
) -> Result<(), crate::protocol::RpcError> {
    if let Some(text) = text {
        builder.push_text(format_resource_text(uri, text, None, None, None));
        return Ok(());
    }
    let Some(blob) = blob else {
        return Ok(());
    };
    let data = BASE64.decode(blob).map_err(|_| {
        acp_invalid_params("invalid prompt block: embedded resource blob is not valid base64")
    })?;
    if is_image_resource(mime_type) {
        let display = resource_display_name(uri, None, None);
        if data.len() > MAX_ACP_RESOURCE_BYTES {
            builder.push_text(format_resource_text(
                uri,
                &format!(
                    "[Embedded image too large to inline: {} bytes, cap={MAX_ACP_RESOURCE_BYTES}]",
                    data.len()
                ),
                None,
                None,
                None,
            ));
        } else if let Some(mime) = sniff_image_mime(&data) {
            builder.push_image(uri, &display, &data, mime, true);
        } else {
            builder.push_text(format_resource_text(
                uri,
                "[Image omitted: unsupported image format]",
                None,
                None,
                None,
            ));
        }
        return Ok(());
    }
    let capped = &data[..data.len().min(MAX_ACP_RESOURCE_BYTES)];
    let body = match decode_text_bytes(capped, mime_type) {
        Some(mut body) => {
            if data.len() > MAX_ACP_RESOURCE_BYTES {
                body.push_str(&format!(
                    "\n\n[Truncated to {MAX_ACP_RESOURCE_BYTES} of {} bytes]",
                    data.len()
                ));
            }
            body
        }
        None => format!(
            "[Binary embedded file omitted: {} bytes, mime={}]",
            data.len(),
            mime_type.unwrap_or("unknown")
        ),
    };
    builder.push_text(format_resource_text(uri, &body, None, None, None));
    Ok(())
}

fn decode_image_block(
    builder: &mut Builder,
    data: Option<&str>,
    uri: Option<&str>,
    mime_type: Option<&str>,
) -> Result<(), crate::protocol::RpcError> {
    if let Some(raw) = data.filter(|data| !data.is_empty()) {
        let (declared_mime, payload) = if let Some(rest) = raw.strip_prefix("data:") {
            let Some((header, payload)) = rest.split_once(',') else {
                return Err(acp_invalid_params(
                    "invalid prompt block: malformed image data URL",
                ));
            };
            let mime = header
                .split(';')
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if !header
                .split(';')
                .any(|part| part.trim().eq_ignore_ascii_case("base64"))
            {
                return Err(acp_invalid_params(
                    "invalid prompt block: image data URL must be base64 encoded",
                ));
            }
            (mime.map(str::to_owned), payload)
        } else {
            (mime_type.map(str::to_owned), raw)
        };
        let bytes = BASE64.decode(payload.trim()).map_err(|_| {
            acp_invalid_params("invalid prompt block: image data is not valid base64")
        })?;
        let display = declared_mime.as_deref().unwrap_or("image").to_owned();
        builder.add_image_bytes(
            uri.unwrap_or_default(),
            &display,
            &bytes,
            declared_mime.as_deref(),
        );
        return Ok(());
    }
    if let Some(uri) = uri.filter(|uri| !uri.is_empty()) {
        if let Some(path) = path_from_file_uri(uri) {
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let display = resource_display_name(uri, None, None);
                    builder.add_image_bytes(uri, &display, &bytes, mime_type);
                }
                Err(error) => {
                    builder.push_text(format!("[Could not read attached image: {error}]"))
                }
            }
        } else if uri.starts_with("http://") || uri.starts_with("https://") {
            builder.push_remote_image(uri, mime_type);
        } else {
            builder.push_text(format!("[Image attached: {uri}]"));
        }
        return Ok(());
    }
    Err(acp_invalid_params(
        "invalid prompt block: image requires data or uri",
    ))
}

/// Normalize wire prompt blocks into text + OpenAI-compatible parts.
pub fn normalize_prompt_blocks(
    prompt: &Value,
    cwd: Option<&Path>,
) -> Result<NormalizedPrompt, crate::protocol::RpcError> {
    let blocks = parse_prompt_blocks(prompt)?;
    let mut builder = Builder::new();
    let mut image_blocks = 0usize;
    for block in &blocks {
        match block {
            PromptBlock::Text { text } => {
                if !text.is_empty() {
                    builder.push_text(text.clone());
                }
            }
            PromptBlock::Image {
                data,
                uri,
                mime_type,
            } => {
                image_blocks += 1;
                if image_blocks > MAX_ATTACHMENTS {
                    return Err(acp_invalid_params(format!(
                        "invalid prompt block: more than {MAX_ATTACHMENTS} images"
                    )));
                }
                decode_image_block(
                    &mut builder,
                    data.as_deref(),
                    uri.as_deref(),
                    mime_type.as_deref(),
                )?;
            }
            PromptBlock::ResourceLink {
                uri,
                name,
                title,
                mime_type,
            } => resource_link_parts(
                &mut builder,
                uri,
                name.as_deref(),
                title.as_deref(),
                mime_type.as_deref(),
                cwd,
            ),
            PromptBlock::EmbeddedResource {
                uri,
                mime_type,
                text,
                blob,
            } => embedded_resource_parts(
                &mut builder,
                uri,
                mime_type.as_deref(),
                text.as_deref(),
                blob.as_deref(),
            )?,
        }
    }
    let total_text: usize = builder
        .parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(text) => Some(text.len()),
            ContentPart::ImageUrl { .. } => None,
        })
        .sum();
    if total_text > MAX_PROMPT_TEXT_BYTES {
        return Err(acp_invalid_params(format!(
            "invalid prompt block: normalized text exceeds {MAX_PROMPT_TEXT_BYTES} bytes"
        )));
    }
    let text_only = blocks
        .iter()
        .all(|block| matches!(block, PromptBlock::Text { .. }));
    let text = builder.text_parts.join("\n");
    let parts = builder.parts;
    let attachments = builder.attachments;
    let remote_images = builder.remote_images;
    Ok(NormalizedPrompt {
        text,
        parts,
        text_only,
        attachments,
        remote_images,
    })
}

/// Human-readable `_meta`-free prompt summary for logging (text only, redacted by caller).
pub fn prompt_display_text(prompt: &Value) -> String {
    prompt
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| {
                    (block.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| block.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
