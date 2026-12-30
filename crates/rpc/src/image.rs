//! `image.generate` and `image.render`.
//!
//! Generation routes through the shared `hermes_tools::image_generate::ImageGenerate` provider
//! dispatcher (or an injectable [`ImageBackend`] seam); local results become data URLs within the
//! caller's byte cap. Rendering lays out a local PNG/BMP image as kitty virtual placements or
//! truecolor Unicode half-block cells, honoring `display.inline_images`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_tools::image_codec::{self, RgbaImage};
use hermes_tools::image_generate::ImageGenerate;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::RpcError;

const E_PROMPT_REQUIRED: i32 = 4071;
const E_COLS_ROWS: i32 = 4072;
const E_GENERATE: i32 = 5071;
const DEFAULT_MAX_BYTES: usize = 8_000_000;
const MAX_MAX_BYTES: usize = 16_000_000;
const MAX_PREVIEW_COLS: u32 = 64;
const MAX_PREVIEW_ROWS: u32 = 16;
const CELL_W: f64 = 8.0;
const CELL_H: f64 = 16.0;
const RENDERABLE_EXTENSIONS: [&str; 8] = [
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tiff", ".tif",
];
const ROWCOL_DIACRITICS: [u32; 16] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedImage {
    pub image: String,
}

/// Injectable image-generation seam (`image.generate`).
#[async_trait]
pub trait ImageBackend: Send + Sync {
    fn available(&self, _profile_root: &Path) -> bool {
        false
    }

    async fn generate(
        &self,
        _profile_root: &Path,
        _prompt: &str,
        _aspect_ratio: &str,
    ) -> Result<GeneratedImage, String> {
        Err("image generation is unavailable on this backend".to_owned())
    }
}

pub(crate) struct ProfileImageBackend;

#[async_trait]
impl ImageBackend for ProfileImageBackend {
    fn available(&self, profile_root: &Path) -> bool {
        ImageGenerate::available(profile_root)
    }

    async fn generate(
        &self,
        profile_root: &Path,
        prompt: &str,
        aspect_ratio: &str,
    ) -> Result<GeneratedImage, String> {
        let raw = ImageGenerate::new(profile_root)
            .invoke(&json!({"prompt": prompt, "aspect_ratio": aspect_ratio}))
            .await;
        let value: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({"error": raw}));
        if value.get("success").and_then(Value::as_bool) == Some(false)
            || value.get("error").and_then(Value::as_str).is_some()
        {
            return Err(value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("generation failed")
                .to_owned());
        }
        let image = value
            .get("image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Ok(GeneratedImage { image })
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn sniff_image_mime(bytes: &[u8], path: Option<&Path>) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"GIF8") {
        return "image/gif";
    }
    if path
        .and_then(|path| path.extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"))
    {
        return "image/jpeg";
    }
    "image/png"
}

fn data_url_for_ref(image_ref: &str, cap: usize) -> Option<String> {
    if image_ref.is_empty() {
        return None;
    }
    if image_ref.starts_with("data:") {
        return (image_ref.len() <= cap).then(|| image_ref.to_owned());
    }
    if image_ref.contains("://") {
        // Remote provider URLs are not fetched by this port (no SSRF/network surface).
        return None;
    }
    let path = expand_tilde(image_ref);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > cap as u64 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() > cap {
        return None;
    }
    let mime = sniff_image_mime(&bytes, Some(&path));
    Some(format!("data:{mime};base64,{}", BASE64.encode(bytes)))
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

pub(crate) async fn generate(
    profile_root: &Path,
    params: &Map<String, Value>,
    backend: &dyn ImageBackend,
) -> Result<Value, RpcError> {
    let available = backend.available(profile_root);
    if truthy(params.get("probe")) {
        return Ok(json!({"available": available}));
    }
    if !available {
        return Ok(json!({
            "available": false,
            "success": false,
            "error": "No image generation backend configured (run `hermes tools` to enable one).",
        }));
    }
    let prompt = params
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return Err(RpcError::new(E_PROMPT_REQUIRED, "prompt required"));
    }
    let aspect = params
        .get("aspect_ratio")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("square")
        .to_ascii_lowercase();
    let cap = params
        .get("max_bytes")
        .and_then(Value::as_i64)
        .map(|value| value.max(1) as usize)
        .unwrap_or(DEFAULT_MAX_BYTES)
        .min(MAX_MAX_BYTES);
    let generated = backend
        .generate(profile_root, prompt, &aspect)
        .await
        .map_err(|error| RpcError::new(E_GENERATE, error))?;
    let mut result = json!({
        "available": true,
        "success": true,
        "image": generated.image,
    });
    if let Some(data_url) = data_url_for_ref(&generated.image, cap) {
        result["image_data"] = json!(data_url);
    }
    Ok(result)
}

fn configured_inline_mode(profile_root: &Path) -> Option<Value> {
    let raw = hermes_config::profile_config::read_config(profile_root).ok()?;
    let merged = hermes_config::document::merged_config(&raw).ok()?;
    hermes_config::document::get_path(&merged, "display.inline_images")
        .ok()
        .flatten()
        .cloned()
}

fn resolve_inline_mode(profile_root: &Path, graphics: bool, terminal: &str) -> &'static str {
    let configured = configured_inline_mode(profile_root);
    if configured.as_ref().is_some_and(|value| {
        value.as_bool() == Some(false)
            || value
                .as_str()
                .is_some_and(|text| text.trim().eq_ignore_ascii_case("off"))
    }) {
        return "off";
    }
    let raw = configured
        .as_ref()
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_owned());
    let mode = match raw.as_str() {
        "auto" | "kitty" | "iterm" | "unicode" | "off" => raw.as_str(),
        _ => "auto",
    };
    let mode = if mode == "iterm" { "auto" } else { mode };
    if mode == "off" {
        return "off";
    }
    if mode == "unicode" || !graphics {
        return "unicode";
    }
    if mode == "kitty" {
        return "kitty";
    }
    if terminal == "kitty" {
        "kitty"
    } else {
        "unicode"
    }
}

fn local_image_path(candidate: &str) -> Option<PathBuf> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed.contains("://") || trimmed.starts_with("data:") {
        return None;
    }
    let path = expand_tilde(trimmed);
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))?;
    if !RENDERABLE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    metadata.file_type().is_file().then_some(path)
}

fn grid_for(width: u32, height: u32, max_cols: u32, max_rows: u32) -> (u32, u32) {
    let width_f = f64::from(width.max(1));
    let height_f = f64::from(height.max(1));
    let mut cols = max_cols.min(((width_f / CELL_W).ceil() as u32).max(1));
    let mut rows = ((f64::from(cols) * height_f / width_f * CELL_W / CELL_H).round() as u32).max(1);
    if rows > max_rows {
        rows = max_rows;
        let suggested = (f64::from(rows) * width_f / height_f * CELL_H / CELL_W).round() as u32;
        cols = suggested.max(1).min(cols);
    }
    (cols.max(1), rows.max(1))
}

fn kitty_image_id(path: &Path, cols: u32, rows: u32) -> u32 {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let metadata = std::fs::metadata(path).ok();
    let modified = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or((0, 0));
    let size = metadata.map(|metadata| metadata.len()).unwrap_or(0);
    let key = format!(
        "{}:{}:{}:{}x{}",
        canonical.display(),
        modified.0,
        size.max(u64::from(modified.1)),
        cols,
        rows
    );
    let digest = Sha256::digest(key.as_bytes());
    let value = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let span = 0x00FF_FFFFu32 - 0x8000;
    0x8000 + (value % span)
}

fn kitty_apc(control: &str, data: &str) -> String {
    let mut pieces: Vec<&str> = data
        .as_bytes()
        .chunks(4096)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
        .collect();
    if pieces.is_empty() {
        pieces.push("");
    }
    let last = pieces.len().saturating_sub(1);
    pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| {
            let prefix = if index == 0 {
                format!("{control},")
            } else {
                String::new()
            };
            format!(
                "\x1b_G{prefix}m={};{piece}\x1b\\",
                usize::from(index != last)
            )
        })
        .collect()
}

fn unicode_cells(image: &RgbaImage, cols: u32, rows: u32) -> Value {
    let resized = image
        .resize(cols, rows.saturating_mul(2))
        .unwrap_or_else(|_| image.clone());
    let mut out_rows = Vec::with_capacity(rows as usize);
    for row in 0..rows {
        let mut out_cells = Vec::with_capacity(cols as usize);
        for col in 0..cols {
            let top = resized.pixel(col, row * 2);
            let bottom = resized.pixel(col, row * 2 + 1);
            let mut cell = Vec::with_capacity(8);
            cell.extend_from_slice(&top);
            cell.extend_from_slice(&bottom);
            out_cells.push(cell);
        }
        out_rows.push(out_cells);
    }
    Value::Array(
        out_rows
            .into_iter()
            .map(|row| {
                Value::Array(
                    row.into_iter()
                        .map(|cell| Value::Array(cell.into_iter().map(|v| json!(v)).collect()))
                        .collect(),
                )
            })
            .collect(),
    )
}

pub(crate) fn render(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let parse_dim = |key: &str| -> Result<i64, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(0),
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|value| value as i64))
                .ok_or_else(|| RpcError::new(E_COLS_ROWS, "cols and rows must be integers")),
            Some(Value::String(text)) => text
                .trim()
                .parse::<i64>()
                .map_err(|_| RpcError::new(E_COLS_ROWS, "cols and rows must be integers")),
            Some(_) => Err(RpcError::new(E_COLS_ROWS, "cols and rows must be integers")),
        }
    };
    let cols = parse_dim("cols")?;
    let rows = parse_dim("rows")?;
    let graphics = params.get("graphics").and_then(Value::as_bool) == Some(true);
    let terminal = if params.get("terminal").and_then(Value::as_str) == Some("kitty") {
        "kitty"
    } else {
        "unicode"
    };
    let mode = resolve_inline_mode(profile_root, graphics, terminal);
    if mode == "off" {
        return Ok(json!({"mode": "off"}));
    }
    let max_cols = cols.clamp(0, i64::from(MAX_PREVIEW_COLS)) as u32;
    let max_rows = rows.clamp(0, i64::from(MAX_PREVIEW_ROWS)) as u32;
    if max_cols < 1 || max_rows < 1 {
        return Ok(json!({"mode": "off"}));
    }
    let Some(path) = local_image_path(path) else {
        return Ok(json!({"mode": "off"}));
    };
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) if metadata.len() <= 64 * 1024 * 1024 => metadata,
        _ => return Ok(json!({"mode": "off"})),
    };
    let _ = metadata;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(json!({"mode": "off"})),
    };
    let Ok((image, _mime)) = image_codec::decode_image(&bytes) else {
        return Ok(json!({"mode": "off"}));
    };
    let (cols, rows) = grid_for(image.width(), image.height(), max_cols, max_rows);
    if mode == "unicode" {
        return Ok(json!({
            "mode": "unicode",
            "cols": cols,
            "rows": rows,
            "cells": unicode_cells(&image, cols, rows),
        }));
    }
    let image_id = kitty_image_id(&path, cols, rows);
    let color = format!("#{:06x}", image_id & 0x00FF_FFFF);
    let padded = image
        .resize(cols.saturating_mul(16), rows.saturating_mul(32))
        .unwrap_or_else(|_| image.clone());
    let png = image_codec::encode_png(&padded).unwrap_or_default();
    let payload = BASE64.encode(&png);
    let transmit = kitty_apc(
        &format!("a=T,U=1,i={image_id},c={cols},r={rows},f=100,q=2"),
        &payload,
    );
    let placeholder_char = '\u{10eeee}';
    let placeholder: Vec<String> = (0..rows)
        .map(|row| {
            let diacritic =
                char::from_u32(ROWCOL_DIACRITICS[(row as usize).min(ROWCOL_DIACRITICS.len() - 1)])
                    .unwrap_or('\u{0000}');
            let mut line = String::new();
            line.push(placeholder_char);
            line.push(diacritic);
            for _ in 1..cols {
                line.push(placeholder_char);
            }
            line
        })
        .collect();
    Ok(json!({
        "mode": "kitty",
        "cols": cols,
        "rows": rows,
        "color": color,
        "transmit": transmit,
        "placeholder": placeholder,
    }))
}
