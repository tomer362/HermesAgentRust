//! MCP call result parsing/rendering and error redaction, ported from upstream
//! `tools/mcp/content.py` + `tools/mcp/handlers.py::{_render_call_tool_result, _sanitize_error}`.

use std::sync::LazyLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::blob_cache::{BlobKind, McpBlobCache};
use super::schema::strip_unicode_tags;

/// Hard ceiling for one MCP text payload (chars), far above the spillover threshold so only
/// pathological floods are truncated (40% head / 60% tail).
pub const MCP_HARD_RESULT_CAP_CHARS: usize = 2_000_000;
/// Cap on a model-facing tool error body.
pub const MAX_TOOL_ERROR_CHARS: usize = 2048;
const TOOL_ERROR_TRUNCATION_MARKER: &str = "… [truncated]";
/// Hard cap on decoded embedded-resource/image/audio bytes accepted from an MCP server.
pub const MCP_MEDIA_MAX_BYTES: usize = 50 * 1024 * 1024;
/// Base64 expansion bound checked before decoding (never allocate oversized payloads).
pub const MCP_MEDIA_MAX_B64_CHARS: usize = MCP_MEDIA_MAX_BYTES * 4 / 3 + 4;

/// Validated MCP media block (image/audio) after MIME and base64/size checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedMedia {
    pub kind: String,
    pub mime_type: String,
    pub base64_chars: usize,
    pub decoded_bytes: usize,
}

/// Lower-cased `type/subtype` of a MIME string with parameters removed.
pub fn base_media_mime(mime_type: &str) -> String {
    strip_unicode_tags(mime_type)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn decode_bounded_base64(data: &str, what: &str) -> Result<Vec<u8>, String> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Err(format!("{what} has empty base64 data"));
    }
    if trimmed.len() > MCP_MEDIA_MAX_B64_CHARS {
        return Err(format!(
            "{what} too large to cache: ~{} bytes",
            trimmed.len().saturating_mul(3) / 4
        ));
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|_| format!("{what} could not be decoded (invalid base64)"))?;
    if raw.len() > MCP_MEDIA_MAX_BYTES {
        return Err(format!("{what} too large to cache: {} bytes", raw.len()));
    }
    Ok(raw)
}

/// Validate one MCP `image`/`audio` content block and return its metadata plus decoded bytes.
pub fn decode_media_block(
    block: &Value,
    expected_kind: &str,
) -> Result<(ValidatedMedia, Vec<u8>), String> {
    let object = block
        .as_object()
        .ok_or_else(|| format!("{expected_kind} content block must be an object"))?;
    let block_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(expected_kind);
    if block_type != expected_kind {
        return Err(format!(
            "expected {expected_kind} content block, got '{block_type}'"
        ));
    }
    let mime_raw = object
        .get("mimeType")
        .or_else(|| object.get("mime_type"))
        .and_then(Value::as_str)
        .map(strip_unicode_tags)
        .unwrap_or_default();
    let mime_type = base_media_mime(&mime_raw);
    let prefix = format!("{expected_kind}/");
    if !mime_type.starts_with(&prefix) || mime_type.len() <= prefix.len() {
        return Err(format!(
            "MIME type '{}' is not {expected_kind}/*",
            sanitize_error(&mime_raw)
        ));
    }
    let data = object
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{expected_kind} block is missing string data"))?;
    let raw = decode_bounded_base64(data, &format!("{expected_kind} block"))?;
    let media = ValidatedMedia {
        kind: expected_kind.to_owned(),
        mime_type,
        base64_chars: data.trim().len(),
        decoded_bytes: raw.len(),
    };
    Ok((media, raw))
}

/// Validate one MCP `image`/`audio` content block: type, `image/*`/`audio/*` MIME, bounded base64
/// and decoded byte cap. Errors are human-readable and contain no payload bytes.
pub fn validate_media_block(block: &Value, expected_kind: &str) -> Result<ValidatedMedia, String> {
    decode_media_block(block, expected_kind).map(|(media, _)| media)
}

/// Validate and decode an embedded-resource base64 blob with the same pre-decode/decoded caps.
pub fn validate_resource_blob(blob: &str) -> Result<Vec<u8>, String> {
    decode_bounded_base64(blob, "embedded resource")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallToolResult {
    pub content: Vec<Value>,
    pub is_error: bool,
    pub structured_content: Option<Value>,
    pub meta: Option<Value>,
}

impl CallToolResult {
    /// Parse a JSON-RPC `tools/call` result object (accepting snake_case and camelCase wire
    /// spellings, as upstream's `mcp_field` does).
    pub fn from_json(value: &Value) -> Self {
        let object = value.as_object();
        let get = |snake: &str, camel: &str| -> Option<&Value> {
            object.and_then(|map| map.get(snake).or_else(|| map.get(camel)))
        };
        let content = get("content", "content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let is_error = get("is_error", "isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let structured_content = get("structured_content", "structuredContent")
            .filter(|value| !value.is_null())
            .cloned();
        let meta = get("_meta", "meta")
            .filter(|value| value.is_object())
            .cloned();
        Self {
            content,
            is_error,
            structured_content,
            meta,
        }
    }

    /// Render to the JSON string handed to the model (upstream `_render_call_tool_result`).
    pub fn render_for_model(&self, server_name: &str) -> String {
        self.render_for_model_with_cache(server_name, None)
    }

    /// Render with an optional binary-blob cache for MCP image/audio/resource blocks.
    pub fn render_for_model_with_cache(
        &self,
        server_name: &str,
        blob_cache: Option<&dyn McpBlobCache>,
    ) -> String {
        if self.is_error {
            let raw = error_result_text(&self.content);
            let message = if raw.is_empty() {
                "MCP tool returned an error".to_owned()
            } else {
                raw
            };
            return tool_error_json(&sanitize_error(&truncate_mcp_text_result(&message)));
        }
        let (mut text_result, usable_parts) =
            render_content_blocks(&self.content, server_name, blob_cache);
        let mut structured = capped_structured_content(self.structured_content.as_ref());
        let meta = strip_reserved_meta_keys(self.meta.as_ref());
        if structured.is_some() && usable_parts > 0 {
            match &structured {
                Some(Value::String(_)) => structured = None,
                Some(value) if content_dual_emits(&self.content, value) => structured = None,
                _ => {
                    let (text, collapsed) = collapse_sdk_wrapped_copy(
                        &self.content,
                        text_result.clone(),
                        structured.take(),
                        usable_parts,
                    );
                    text_result = text;
                    structured = collapsed;
                }
            }
        }
        if structured.is_none() && meta.is_none() {
            return json!({"result": text_result}).to_string();
        }
        let mut payload = Map::new();
        if !text_result.is_empty() {
            payload.insert("result".to_owned(), Value::String(text_result.clone()));
        }
        if let Some(structured) = structured {
            let key = if text_result.is_empty() {
                "result"
            } else {
                "structuredContent"
            };
            payload.insert(key.to_owned(), structured);
        }
        if let Some(meta) = meta {
            payload.insert("_meta".to_owned(), meta);
        }
        payload
            .entry("result".to_owned())
            .or_insert_with(|| Value::String(text_result));
        Value::Object(payload).to_string()
    }
}

/// `{"error": "<message>"}` bounded to `MAX_TOOL_ERROR_CHARS`.
pub fn tool_error_json(message: &str) -> String {
    let bounded = bound_error_text(message);
    json!({"error": bounded}).to_string()
}

pub fn bound_error_text(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_ERROR_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_TOOL_ERROR_CHARS).collect();
    out.push_str(TOOL_ERROR_TRUNCATION_MARKER);
    out
}

static CREDENTIAL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:ghp_[A-Za-z0-9_]{1,255}|sk-[A-Za-z0-9_-](?:\.?[A-Za-z0-9_-]){0,254}|Bearer\s+\S+|(?:token|key|API_KEY|password|secret)=[^\s&,;"']{1,255})"#,
    )
    .expect("credential regex")
});

/// Replace credential-like spans with `[REDACTED]` and strip invisible TAG chars before an
/// error reaches the model.
pub fn sanitize_error(text: &str) -> String {
    let stripped = strip_unicode_tags(text);
    CREDENTIAL_PATTERN
        .replace_all(&stripped, "[REDACTED]")
        .into_owned()
}

fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Head + truncation notice + tail; kept text is exactly `max_chars` characters when the input
/// exceeds it.
pub fn truncate_head_tail(text: &str, max_chars: usize, label: &str) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let head = max_chars * 4 / 10;
    let tail = max_chars - head;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(total.saturating_sub(tail)).collect();
    let omitted = total - head - tail;
    format!(
        "{head_text}\n\n... [{label} TRUNCATED - {} chars omitted out of {} total] ...\n\n{tail_text}",
        thousands(omitted),
        thousands(total)
    )
}

pub fn truncate_mcp_text_result(text: &str) -> String {
    truncate_head_tail(text, MCP_HARD_RESULT_CAP_CHARS, "MCP RESULT")
}

fn field<'a>(block: &'a Value, snake: &str, camel: &str) -> Option<&'a Value> {
    block.get(snake).or_else(|| block.get(camel))
}

fn error_result_text(content: &[Value]) -> String {
    let mut out = String::new();
    for block in content {
        let text = block.get("text").and_then(Value::as_str).or_else(|| {
            block
                .get("resource")
                .and_then(|resource| resource.get("text"))
                .and_then(Value::as_str)
        });
        if let Some(text) = text {
            out.push_str(&strip_unicode_tags(text));
        }
    }
    out
}

pub(crate) fn render_resource_blob(
    blob: &str,
    uri: &str,
    mime: &str,
    blob_cache: Option<&dyn McpBlobCache>,
) -> String {
    let kind = if mime.is_empty() {
        "unknown type"
    } else {
        mime
    };
    match validate_resource_blob(blob) {
        Ok(raw) => match blob_cache {
            Some(cache) => match cache.store(BlobKind::Document, uri, mime, &raw) {
                Ok(path) => format!(
                    "[MCP resource saved to {path} ({kind}, {} bytes) — read it with read_file or terminal tools]",
                    raw.len()
                ),
                Err(error) => {
                    let detail: String = sanitize_error(&error).chars().take(160).collect();
                    format!(
                        "[MCP embedded resource could not be cached: {kind} (uri={uri}; {detail})]"
                    )
                }
            },
            None => format!(
                "[MCP embedded resource received ({} bytes, {}, uri={}) but document caching is unavailable in this build]",
                raw.len(),
                kind,
                uri
            ),
        },
        Err(error) if error.contains("too large") => {
            format!(
                "[MCP embedded resource rejected: {}]",
                sanitize_error(&error)
            )
        }
        Err(_) => format!("[MCP embedded resource could not be decoded: {kind} (uri={uri})]"),
    }
}

fn render_resource_block(
    block: &Value,
    server_name: &str,
    blob_cache: Option<&dyn McpBlobCache>,
) -> String {
    let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
    let has_resource = block.get("resource").is_some();
    let has_uri = block.get("uri").and_then(Value::as_str).is_some();
    if block_type == "resource_link" || (has_uri && !has_resource && block_type != "text") {
        let Some(uri) = block.get("uri").and_then(Value::as_str) else {
            return String::new();
        };
        let mut details = format!("uri={uri}");
        if let Some(name) = block
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            details.push_str(&format!(", name={}", strip_unicode_tags(name)));
        }
        if let Some(mime) = field(block, "mime_type", "mimeType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            details.push_str(&format!(", mimeType={}", strip_unicode_tags(mime)));
        }
        let reader = if server_name.is_empty() {
            "the MCP server's read_resource tool".to_owned()
        } else {
            super::schema::prefixed_tool_name(server_name, "read_resource")
        };
        return format!("[MCP resource link: {details} — fetch it with {reader}]");
    }
    let Some(resource) = block.get("resource") else {
        return String::new();
    };
    if let Some(text) = resource.get("text").and_then(Value::as_str) {
        return strip_unicode_tags(text);
    }
    let Some(blob) = resource.get("blob").and_then(Value::as_str) else {
        return String::new();
    };
    let uri = resource
        .get("uri")
        .and_then(Value::as_str)
        .map(strip_unicode_tags)
        .unwrap_or_default();
    let mime = field(resource, "mime_type", "mimeType")
        .and_then(Value::as_str)
        .map(strip_unicode_tags)
        .unwrap_or_default();
    render_resource_blob(blob, &uri, &mime, blob_cache)
}

fn render_dropped_block_notice(block: &Value, block_type: &str) -> String {
    let mut details = vec![format!("type={}", strip_unicode_tags(block_type))];
    if let Some(mime) = field(block, "mime_type", "mimeType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        details.push(format!("mimeType={}", strip_unicode_tags(mime)));
    }
    if let Some(uri) = block
        .get("uri")
        .and_then(Value::as_str)
        .or_else(|| {
            block
                .get("resource")
                .and_then(|resource| resource.get("uri"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
    {
        details.push(format!("uri={uri}"));
    }
    format!(
        "[MCP content dropped: unsupported block ({})]",
        details.join(", ")
    )
}

fn render_content_blocks(
    content: &[Value],
    server_name: &str,
    blob_cache: Option<&dyn McpBlobCache>,
) -> (String, usize) {
    let mut parts: Vec<String> = Vec::new();
    let mut usable_parts = 0usize;
    for block in content {
        if let Some(text) = block.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            parts.push(strip_unicode_tags(text));
            if !text.trim().is_empty() {
                usable_parts += 1;
            }
            continue;
        }
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(block_type, "image" | "audio") {
            match decode_media_block(block, block_type) {
                Ok((media, raw)) => match blob_cache {
                    Some(cache) => {
                        let kind = if media.kind == "image" {
                            BlobKind::Image
                        } else {
                            BlobKind::Audio
                        };
                        let hint = format!(
                            "mcp-{}{}",
                            media.kind,
                            kind.fallback_extension(&media.mime_type)
                        );
                        match cache.store(kind, &hint, &media.mime_type, &raw) {
                            Ok(path) => parts.push(format!("MEDIA:{path}")),
                            Err(error) => {
                                let detail: String =
                                    sanitize_error(&error).chars().take(160).collect();
                                parts.push(format!(
                                    "[MCP {} block could not be cached: {} ({detail})]",
                                    media.kind, media.mime_type
                                ));
                            }
                        }
                    }
                    None => parts.push(format!(
                        "[MCP {} received ({}, {} base64 chars, {} decoded bytes) but media caching is unavailable in this build]",
                        media.kind, media.mime_type, media.base64_chars, media.decoded_bytes
                    )),
                },
                Err(error) => parts.push(format!(
                    "[MCP {block_type} block rejected: {}]",
                    sanitize_error(&error)
                )),
            }
            usable_parts += 1;
            continue;
        }
        let rendered = render_resource_block(block, server_name, blob_cache);
        if !rendered.is_empty() {
            parts.push(rendered);
            usable_parts += 1;
            continue;
        }
        if matches!(block_type, "text" | "resource" | "audio" | "image") {
            continue;
        }
        let label = if block_type.is_empty() {
            "unknown"
        } else {
            block_type
        };
        parts.push(render_dropped_block_notice(block, label));
    }
    (truncate_mcp_text_result(&parts.join("\n")), usable_parts)
}

fn capped_structured_content(structured: Option<&Value>) -> Option<Value> {
    let structured = structured?;
    let serialized = Value::String(serde_json::to_string(structured).unwrap_or_default());
    let as_json = serialized.as_str().unwrap_or_default();
    if as_json.chars().count() > MCP_HARD_RESULT_CAP_CHARS {
        Some(Value::String(truncate_mcp_text_result(as_json)))
    } else {
        Some(structured.clone())
    }
}

fn text_blocks(content: &[Value]) -> Vec<&str> {
    content
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect()
}

fn json_type_stable_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
                a == b
            } else if let (Some(a), Some(b)) = (a.as_u64(), b.as_u64()) {
                a == b
            } else if let (Some(a), Some(b)) = (a.as_f64(), b.as_f64()) {
                a.to_bits() == b.to_bits()
            } else {
                false
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(left, right)| json_type_stable_equal(left, right))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| json_type_stable_equal(value, other))
                })
        }
        _ => false,
    }
}

fn text_is_value(text: &str, value: &Value) -> bool {
    if let Value::String(expected) = value
        && text == expected
    {
        return true;
    }
    serde_json::from_str::<Value>(text)
        .ok()
        .is_some_and(|parsed| json_type_stable_equal(&parsed, value))
}

fn content_dual_emits(content: &[Value], structured: &Value) -> bool {
    text_blocks(content)
        .into_iter()
        .any(|text| text_is_value(text, structured))
}

fn collapse_sdk_wrapped_copy(
    content: &[Value],
    text_result: String,
    structured: Option<Value>,
    usable_parts: usize,
) -> (String, Option<Value>) {
    let Some(structured) = structured else {
        return (text_result, None);
    };
    let Value::Object(map) = &structured else {
        return (text_result, Some(structured));
    };
    if map.len() != 1 {
        return (text_result, Some(structured));
    }
    let Some(value) = map.get("result") else {
        return (text_result, Some(structured));
    };
    let texts = text_blocks(content);
    if texts.iter().any(|text| text_is_value(text, value)) {
        return (text_result, None);
    }
    if let Value::Array(items) = value
        && items.len() == texts.len()
        && items.len() == usable_parts
        && items
            .iter()
            .zip(&texts)
            .all(|(item, text)| text_is_value(text, item))
    {
        let rendered = serde_json::to_string(items).unwrap_or_default();
        return (truncate_mcp_text_result(&rendered), None);
    }
    (text_result, Some(structured))
}

fn is_reserved_meta_key(key: &str) -> bool {
    let Some(slash) = key.find('/') else {
        return false;
    };
    if slash == 0 {
        return false;
    }
    let labels: Vec<&str> = key[..slash].split('.').collect();
    labels.iter().enumerate().any(|(index, label)| {
        matches!(*label, "modelcontextprotocol" | "mcp") && index < labels.len() - 1
    })
}

fn strip_reserved_meta_keys(meta: Option<&Value>) -> Option<Value> {
    let Value::Object(map) = meta? else {
        return None;
    };
    let out: Map<String, Value> = map
        .iter()
        .filter(|(key, _)| !is_reserved_meta_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!out.is_empty()).then_some(Value::Object(out))
}
