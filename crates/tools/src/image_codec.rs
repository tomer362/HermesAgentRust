//! Pure-Rust raster codec and budget helpers for media preparation.
//!
//! Mirrors the bounded, soft-dependency parts of upstream `tools/image_generation_tool.py`
//! (`_shrink_data_url` / `_fit_inline_budget`), `tools/vision_tools.py`
//! (`_resize_image_for_vision` / `_build_scale_note`) and
//! `tools/vision_tools_image_prep.py` (`_crop_image_region` / `_normalize_to_supported_image`).
//! Only PNG (non-interlaced, 8-bit) and uncompressed BMP are decoded; other rasters pass
//! through unchanged (or fail with the upstream-style convert hint) rather than pulling a
//! native imaging dependency into this port.

use std::io::{Read as _, Write as _};
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
pub const MAX_IMAGE_PIXELS: u64 = 100_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl RgbaImage {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("image has zero dimensions".to_owned());
        }
        if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
            return Err(format!(
                "image dimensions {width}x{height} exceed the {} px limit",
                MAX_IMAGE_DIMENSION
            ));
        }
        let expected = (width as u64)
            .checked_mul(height as u64)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "image dimensions overflow".to_owned())?;
        if expected > MAX_IMAGE_PIXELS * 4 {
            return Err("image pixel count exceeds the safety limit".to_owned());
        }
        if pixels.len() as u64 != expected {
            return Err(format!(
                "RGBA buffer has {} bytes, expected {expected}",
                pixels.len()
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Result<Self, String> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "image dimensions overflow".to_owned())?;
        let mut pixels = Vec::with_capacity(len);
        for _ in 0..width as usize * height as usize {
            pixels.extend_from_slice(&rgba);
        }
        Self::new(width, height, pixels)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let index = ((y as usize * self.width as usize) + x as usize) * 4;
        [
            self.pixels[index],
            self.pixels[index + 1],
            self.pixels[index + 2],
            self.pixels[index + 3],
        ]
    }

    pub fn has_alpha(&self) -> bool {
        self.pixels.chunks_exact(4).any(|pixel| pixel[3] != 255)
    }

    /// Crop to `[x1, y1, x2, y2]`, clamping to image bounds. Zero-area regions return the
    /// upstream error naming the real dimensions.
    pub fn crop(&self, x1: i64, y1: i64, x2: i64, y2: i64) -> Result<Self, String> {
        let clamp = |value: i64, max: i64| value.clamp(0, max);
        let cx1 = clamp(x1, self.width as i64);
        let cy1 = clamp(y1, self.height as i64);
        let cx2 = clamp(x2, self.width as i64);
        let cy2 = clamp(y2, self.height as i64);
        if cx2 <= cx1 || cy2 <= cy1 {
            return Err(format!(
                "Invalid region [{x1}, {y1}, {x2}, {y2}]: crops to zero area after clamping to the image bounds. The image is {}x{} px — pick x1<x2 and y1<y2 inside [0, 0, {}, {}].",
                self.width, self.height, self.width, self.height
            ));
        }
        let width = (cx2 - cx1) as u32;
        let height = (cy2 - cy1) as u32;
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for y in cy1 as u32..cy2 as u32 {
            let start = ((y as usize * self.width as usize) + cx1 as usize) * 4;
            let end = start + width as usize * 4;
            pixels.extend_from_slice(&self.pixels[start..end]);
        }
        Self::new(width, height, pixels)
    }

    /// Bilinear resize. Same dimensions return a clone.
    pub fn resize(&self, new_width: u32, new_height: u32) -> Result<Self, String> {
        if new_width == 0 || new_height == 0 {
            return Err("resized image would have zero dimensions".to_owned());
        }
        if new_width == self.width && new_height == self.height {
            return Ok(self.clone());
        }
        if new_width > MAX_IMAGE_DIMENSION || new_height > MAX_IMAGE_DIMENSION {
            return Err("resized image exceeds dimension limit".to_owned());
        }
        let mut pixels = vec![0u8; new_width as usize * new_height as usize * 4];
        let x_ratio = self.width as f64 / new_width as f64;
        let y_ratio = self.height as f64 / new_height as f64;
        for y in 0..new_height {
            let sy = ((y as f64 + 0.5) * y_ratio - 0.5).clamp(0.0, (self.height - 1) as f64);
            let y0 = sy.floor() as u32;
            let y1 = (y0 + 1).min(self.height - 1);
            let fy = sy - y0 as f64;
            for x in 0..new_width {
                let sx = ((x as f64 + 0.5) * x_ratio - 0.5).clamp(0.0, (self.width - 1) as f64);
                let x0 = sx.floor() as u32;
                let x1 = (x0 + 1).min(self.width - 1);
                let fx = sx - x0 as f64;
                let p00 = self.pixel(x0, y0);
                let p10 = self.pixel(x1, y0);
                let p01 = self.pixel(x0, y1);
                let p11 = self.pixel(x1, y1);
                let dst = ((y as usize * new_width as usize) + x as usize) * 4;
                for channel in 0..4 {
                    let top = p00[channel] as f64 * (1.0 - fx) + p10[channel] as f64 * fx;
                    let bottom = p01[channel] as f64 * (1.0 - fx) + p11[channel] as f64 * fx;
                    let value = top * (1.0 - fy) + bottom * fy;
                    pixels[dst + channel] = value.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        Self::new(new_width, new_height, pixels)
    }

    /// Fit inside `max_side` preserving aspect ratio; no-op when already within bounds.
    pub fn thumbnail(&self, max_side: u32) -> Result<Self, String> {
        let side = max_side.max(1);
        let longest = self.width.max(self.height);
        if longest <= side {
            return Ok(self.clone());
        }
        let scale = side as f64 / longest as f64;
        let width = ((self.width as f64 * scale).round() as u32).max(1);
        let height = ((self.height as f64 * scale).round() as u32).max(1);
        self.resize(width, height)
    }
}

pub fn decode_image(bytes: &[u8]) -> Result<(RgbaImage, &'static str), String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes).map(|image| (image, "image/png"))
    } else if bytes.starts_with(b"BM") {
        decode_bmp(bytes).map(|image| (image, "image/bmp"))
    } else {
        Err(
            "image format is not decodable by the built-in PNG/BMP codec (convert to PNG or JPEG and retry)"
                .to_owned(),
        )
    }
}

pub fn decode_png(bytes: &[u8]) -> Result<RgbaImage, String> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("not a PNG image".to_owned());
    }
    let mut offset = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut saw_ihdr = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut transparency: Vec<u8> = Vec::new();
    let mut idat = Vec::new();
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| "PNG chunk length overflow".to_owned())?;
        if data_end + 4 > bytes.len() {
            return Err("truncated PNG chunk".to_owned());
        }
        let data = &bytes[data_start..data_end];
        match chunk_type {
            b"IHDR" => {
                if data.len() != 13 {
                    return Err("invalid PNG IHDR chunk".to_owned());
                }
                width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                let bit_depth = data[8];
                color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if width == 0
                    || height == 0
                    || width > MAX_IMAGE_DIMENSION
                    || height > MAX_IMAGE_DIMENSION
                {
                    return Err(format!(
                        "PNG dimensions {width}x{height} are outside the supported range"
                    ));
                }
                if (width as u64) * (height as u64) > MAX_IMAGE_PIXELS {
                    return Err("PNG pixel count exceeds the safety limit".to_owned());
                }
                if bit_depth != 8 || compression != 0 || filter != 0 || interlace != 0 {
                    return Err(
                        "PNG must be 8-bit, non-interlaced with standard filters to be processed"
                            .to_owned(),
                    );
                }
                if !matches!(color_type, 0 | 2 | 3 | 4 | 6) {
                    return Err(format!("unsupported PNG color type {color_type}"));
                }
                saw_ihdr = true;
            }
            b"PLTE" => {
                palette = data
                    .chunks_exact(3)
                    .map(|entry| [entry[0], entry[1], entry[2]])
                    .collect();
            }
            b"tRNS" => transparency = data.to_vec(),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        offset = data_end + 4;
    }
    if !saw_ihdr {
        return Err("PNG is missing IHDR".to_owned());
    }
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => unreachable!(),
    };
    let stride = width as usize * channels;
    let expected = height as usize * (stride + 1);
    let decoder = ZlibDecoder::new(std::io::Cursor::new(&idat));
    let mut filtered = Vec::new();
    decoder
        .take(expected as u64 + 1)
        .read_to_end(&mut filtered)
        .map_err(|error| format!("invalid PNG compressed data: {error}"))?;
    if filtered.len() < expected {
        return Err("PNG image data is truncated".to_owned());
    }
    let bpp = channels;
    let mut rows = vec![0u8; height as usize * stride];
    let mut previous = vec![0u8; stride];
    for row in 0..height as usize {
        let source = &filtered[row * (stride + 1)..(row + 1) * (stride + 1)];
        let filter_type = source[0];
        let scan = &source[1..];
        let current = &mut rows[row * stride..(row + 1) * stride];
        for index in 0..stride {
            let left = if index >= bpp {
                current[index - bpp]
            } else {
                0
            };
            let up = previous[index];
            let up_left = if index >= bpp {
                previous[index - bpp]
            } else {
                0
            };
            let value = match filter_type {
                0 => scan[index],
                1 => scan[index].wrapping_add(left),
                2 => scan[index].wrapping_add(up),
                3 => scan[index].wrapping_add(((left as u16 + up as u16) / 2) as u8),
                4 => scan[index].wrapping_add(paeth(left, up, up_left)),
                other => return Err(format!("unsupported PNG filter type {other}")),
            };
            current[index] = value;
        }
        previous.copy_from_slice(current);
    }
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for row in 0..height as usize {
        let line = &rows[row * stride..(row + 1) * stride];
        for x in 0..width as usize {
            let (r, g, b, a) = match color_type {
                0 => (line[x], line[x], line[x], 255),
                2 => (line[x * 3], line[x * 3 + 1], line[x * 3 + 2], 255),
                3 => {
                    let index = line[x] as usize;
                    let entry = palette.get(index).copied().unwrap_or([0, 0, 0]);
                    let alpha = transparency.get(index).copied().unwrap_or(255);
                    (entry[0], entry[1], entry[2], alpha)
                }
                4 => (line[x * 2], line[x * 2], line[x * 2], line[x * 2 + 1]),
                6 => (
                    line[x * 4],
                    line[x * 4 + 1],
                    line[x * 4 + 2],
                    line[x * 4 + 3],
                ),
                _ => unreachable!(),
            };
            pixels.extend_from_slice(&[r, g, b, a]);
        }
    }
    RgbaImage::new(width, height, pixels)
}

fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
    let p = left as i32 + up as i32 - up_left as i32;
    let pa = (p - left as i32).abs();
    let pb = (p - up as i32).abs();
    let pc = (p - up_left as i32).abs();
    if pa <= pb && pa <= pc {
        left
    } else if pb <= pc {
        up
    } else {
        up_left
    }
}

pub fn decode_bmp(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.len() < 54 || !bytes.starts_with(b"BM") {
        return Err("not an uncompressed BMP image".to_owned());
    }
    let pixel_offset = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
    let dib_size = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
    if dib_size < 40 || bytes.len() < 14 + dib_size as usize {
        return Err("unsupported BMP header".to_owned());
    }
    let width = i32::from_le_bytes(bytes[18..22].try_into().unwrap());
    let height_raw = i32::from_le_bytes(bytes[22..26].try_into().unwrap());
    let planes = u16::from_le_bytes(bytes[26..28].try_into().unwrap());
    let bpp = u16::from_le_bytes(bytes[28..30].try_into().unwrap());
    let compression = u32::from_le_bytes(bytes[30..34].try_into().unwrap());
    if width <= 0 || height_raw == 0 || planes != 1 || compression != 0 || !matches!(bpp, 24 | 32) {
        return Err("unsupported BMP encoding (need uncompressed 24/32-bit)".to_owned());
    }
    let width = width as u32;
    let top_down = height_raw < 0;
    let height = height_raw.unsigned_abs();
    if width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || (width as u64) * (height as u64) > MAX_IMAGE_PIXELS
    {
        return Err("BMP dimensions exceed the supported range".to_owned());
    }
    let bytes_per_pixel = (bpp / 8) as usize;
    let row_stride = ((width as usize * bpp as usize + 31) / 32) * 4;
    let needed = pixel_offset
        .checked_add(row_stride.saturating_mul(height as usize))
        .ok_or_else(|| "BMP dimensions overflow".to_owned())?;
    if needed > bytes.len() {
        return Err("BMP pixel data is truncated".to_owned());
    }
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height as usize {
        let source_y = if top_down { y } else { height as usize - 1 - y };
        let row = pixel_offset + source_y * row_stride;
        let dst_row = y * width as usize * 4;
        for x in 0..width as usize {
            let offset = row + x * bytes_per_pixel;
            let b = bytes[offset];
            let g = bytes[offset + 1];
            let r = bytes[offset + 2];
            let a = if bytes_per_pixel == 4 {
                bytes[offset + 3]
            } else {
                255
            };
            let dst = dst_row + x * 4;
            pixels[dst..dst + 4].copy_from_slice(&[r, g, b, a]);
        }
    }
    RgbaImage::new(width, height, pixels)
}

static CRC_TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    table
});

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = CRC_TABLE[index] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn push_chunk(output: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    output.extend_from_slice(&(data.len() as u32).to_be_bytes());
    output.extend_from_slice(chunk_type);
    output.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(chunk_type);
    crc_input.extend_from_slice(data);
    output.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let opaque = !image.has_alpha();
    let color_type = if opaque { 2u8 } else { 6u8 };
    let channels = if opaque { 3usize } else { 4usize };
    let mut raw = Vec::with_capacity(image.height as usize * (1 + image.width as usize * channels));
    for y in 0..image.height {
        raw.push(0);
        for x in 0..image.width {
            let pixel = image.pixel(x, y);
            raw.extend_from_slice(&pixel[..channels]);
        }
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    encoder
        .write_all(&raw)
        .map_err(|error| format!("PNG compress failed: {error}"))?;
    let compressed = encoder
        .finish()
        .map_err(|error| format!("PNG compress failed: {error}"))?;
    let mut output = Vec::with_capacity(compressed.len() + 64);
    output.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&image.width.to_be_bytes());
    ihdr.extend_from_slice(&image.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
    push_chunk(&mut output, b"IHDR", &ihdr);
    push_chunk(&mut output, b"IDAT", &compressed);
    push_chunk(&mut output, b"IEND", &[]);
    Ok(output)
}

pub fn encode_data_url(image: &RgbaImage) -> Result<String, String> {
    let bytes = encode_png(image)?;
    Ok(format!("data:image/png;base64,{}", BASE64.encode(bytes)))
}

/// Re-encode a `data:` image until its URL fits `budget` characters (upstream `_shrink_data_url`).
/// Non-data URLs and undecodable rasters pass through unchanged.
pub fn shrink_data_url(url: &str, budget: usize) -> String {
    if !url.starts_with("data:") {
        return url.to_owned();
    }
    let (bytes, _mime) = match crate::media::parse_data_url(url) {
        Ok(parsed) => parsed,
        Err(_) => return url.to_owned(),
    };
    let Ok((image, _)) = decode_image(&bytes) else {
        return url.to_owned();
    };
    let mut side = image.width.max(image.height).max(1);
    loop {
        let Ok(frame) = image.thumbnail(side) else {
            return url.to_owned();
        };
        let Ok(encoded) = encode_data_url(&frame) else {
            return url.to_owned();
        };
        if encoded.len() <= budget || side <= 256 {
            return encoded;
        }
        let next = ((side as f64 * 0.75).floor() as u32).max(256);
        if next >= side {
            return encoded;
        }
        side = next;
    }
}

/// Downscale the inline `data:` URLs in `urls` so they share `budget` characters together
/// (upstream `_fit_inline_budget`). URLs that are not `data:` URLs and URLs already under their
/// share are returned untouched.
pub fn fit_inline_budget(urls: &[String], budget: usize) -> Vec<String> {
    let inline_count = urls.iter().filter(|url| url.starts_with("data:")).count();
    if inline_count == 0 {
        return urls.to_vec();
    }
    let total: usize = urls
        .iter()
        .filter(|url| url.starts_with("data:"))
        .map(String::len)
        .sum();
    if total <= budget {
        return urls.to_vec();
    }
    let share = (budget / inline_count).max(1);
    urls.iter()
        .map(|url| {
            if url.starts_with("data:") && url.len() > share {
                shrink_data_url(url, share)
            } else {
                url.clone()
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScaleInfo {
    pub orig_width: u32,
    pub orig_height: u32,
    pub new_width: u32,
    pub new_height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropOffset {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Coordinate-mapping disclosure for downscale and/or region crop (upstream `_build_scale_note`).
pub fn build_scale_note(scale: Option<&ScaleInfo>, crop: Option<&CropOffset>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(scale) = scale {
        let fx = scale.orig_width as f64 / scale.new_width.max(1) as f64;
        let fy = scale.orig_height as f64 / scale.new_height.max(1) as f64;
        let axes = if format!("{fx:.2}") == format!("{fy:.2}") {
            format!("any coordinates you report by {fx:.2}")
        } else {
            format!("any x coordinates you report by {fx:.2} and any y coordinates by {fy:.2}")
        };
        parts.push(format!(
            "Image downscaled from {}x{} to {}x{} for vision; multiply {axes} to map back to the original image.",
            scale.orig_width, scale.orig_height, scale.new_width, scale.new_height
        ));
    }
    if let Some(crop) = crop {
        parts.push(format!(
            "Analysis was performed on a cropped region of the original image starting at offset ({}, {}); coordinates are relative to that crop origin — add the offset to map back to the full image.",
            crop.x, crop.y
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Resize/normalize a raster image so its base64 data URL fits `max_data_url_bytes` and its
/// longest edge fits `max_dimension` (upstream `_resize_image_for_vision`). Returns the
/// original bytes/mime when already under both caps.
pub fn resize_for_vision(
    bytes: &[u8],
    mime: &str,
    max_data_url_bytes: usize,
    max_dimension: Option<u32>,
) -> Result<(Vec<u8>, String, Option<ScaleInfo>), String> {
    let (image, _) = decode_image(bytes)?;
    let orig_width = image.width();
    let orig_height = image.height();
    let original_url_len = (bytes.len() * 4) / 3 + 100;
    let dimensions_ok = max_dimension.is_none_or(|max| orig_width.max(orig_height) <= max);
    if original_url_len <= max_data_url_bytes && dimensions_ok {
        return Ok((bytes.to_vec(), mime.to_owned(), None));
    }
    let mut current = image;
    let mut best: Option<(Vec<u8>, ScaleInfo)> = None;
    for attempt in 0..5 {
        if attempt > 0 {
            let next_width = ((current.width() as f64 * 0.5).floor() as u32).max(64);
            let next_height = ((current.height() as f64 * 0.5).floor() as u32).max(64);
            if next_width == current.width() && next_height == current.height() {
                break;
            }
            let (new_width, new_height) = if next_width == 64 && current.width() > 0 {
                (
                    64,
                    ((current.height() as f64 * (64.0 / current.width() as f64)).floor() as u32)
                        .max(64),
                )
            } else if next_height == 64 && current.height() > 0 {
                (
                    ((current.width() as f64 * (64.0 / current.height() as f64)).floor() as u32)
                        .max(64),
                    64,
                )
            } else {
                (next_width, next_height)
            };
            if new_width == current.width() && new_height == current.height() {
                break;
            }
            current = current.resize(new_width, new_height)?;
        }
        let encoded = encode_png(&current)?;
        let url_len = (encoded.len() * 4) / 3 + 100;
        let dims_ok = max_dimension.is_none_or(|max| current.width().max(current.height()) <= max);
        let scale = ScaleInfo {
            orig_width,
            orig_height,
            new_width: current.width(),
            new_height: current.height(),
        };
        best = Some((encoded.clone(), scale));
        if url_len <= max_data_url_bytes && dims_ok {
            return Ok((encoded, "image/png".to_owned(), Some(scale)));
        }
    }
    let Some((encoded, scale)) = best else {
        return Ok((bytes.to_vec(), mime.to_owned(), None));
    };
    Ok((encoded, "image/png".to_owned(), Some(scale)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient_image(width: u32, height: u32) -> RgbaImage {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(&[
                    (x * 3 % 256) as u8,
                    (y * 5 % 256) as u8,
                    ((x + y) % 256) as u8,
                    255,
                ]);
            }
        }
        RgbaImage::new(width, height, pixels).unwrap()
    }

    fn noise_image(width: u32, height: u32) -> RgbaImage {
        let mut state = 0x1234_5678u32;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            pixels.extend_from_slice(&[state as u8, (state >> 8) as u8, (state >> 16) as u8, 255]);
        }
        RgbaImage::new(width, height, pixels).unwrap()
    }

    #[test]
    fn png_roundtrip_and_crop_preserve_pixels() {
        let image = gradient_image(12, 8);
        let encoded = encode_png(&image).unwrap();
        let decoded = decode_png(&encoded).unwrap();
        assert_eq!(decoded.width(), 12);
        assert_eq!(decoded.height(), 8);
        assert_eq!(decoded.pixel(5, 3), image.pixel(5, 3));

        let cropped = decoded.crop(2, 1, 8, 5).unwrap();
        assert_eq!((cropped.width(), cropped.height()), (6, 4));
        assert_eq!(cropped.pixel(0, 0), image.pixel(2, 1));

        let clamped = decoded.crop(-5, -5, 200, 200).unwrap();
        assert_eq!((clamped.width(), clamped.height()), (12, 8));
        let error = decoded.crop(50, 50, 60, 60).unwrap_err();
        assert!(error.contains("12x8"), "{error}");
    }

    #[test]
    fn alpha_is_preserved_and_opaque_images_encode_as_rgb() {
        let opaque = gradient_image(4, 4);
        let encoded = encode_png(&opaque).unwrap();
        // IHDR color type byte: offset 8 (len) + 4 (type) + 8 + 9 = color type at byte 25.
        assert_eq!(encoded[25], 2);
        let mut pixels = opaque.pixels().to_vec();
        pixels[3] = 128;
        let with_alpha = RgbaImage::new(4, 4, pixels).unwrap();
        let encoded = encode_png(&with_alpha).unwrap();
        assert_eq!(encoded[25], 6);
        let decoded = decode_png(&encoded).unwrap();
        assert_eq!(decoded.pixel(0, 0)[3], 128);
    }

    #[test]
    fn bmp_decodes_bottom_up_bgr() {
        // 2x2 24-bit BMP, bottom-up: bottom row blue, top row red.
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(54u32 + 16).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        // bottom row: two blue pixels (BGR) + 2 padding bytes
        bmp.extend_from_slice(&[255, 0, 0, 255, 0, 0, 0, 0]);
        // top row: two red pixels (BGR) + padding
        bmp.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0]);
        let decoded = decode_bmp(&bmp).unwrap();
        assert_eq!(decoded.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(decoded.pixel(0, 1), [0, 0, 255, 255]);
    }

    #[test]
    fn shrink_data_url_fits_budget_and_preserves_aspect() {
        let image = noise_image(600, 300);
        let url = encode_data_url(&image).unwrap();
        assert!(url.len() > 100_000);
        let shrunk = shrink_data_url(&url, 150_000);
        assert!(shrunk.len() <= 150_000, "len={}", shrunk.len());
        let (bytes, mime) = crate::media::parse_data_url(&shrunk).unwrap();
        assert_eq!(mime, "image/png");
        let decoded = decode_png(&bytes).unwrap();
        assert!(decoded.width() < 600);
        let ratio = decoded.width() as f64 / decoded.height() as f64;
        assert!((ratio - 2.0).abs() < 0.1, "ratio={ratio}");
        // Non-data URLs pass through.
        assert_eq!(shrink_data_url("https://x/y.png", 10), "https://x/y.png");
    }

    #[test]
    fn fit_inline_budget_shares_across_data_urls_only() {
        let image = noise_image(400, 400);
        let big = encode_data_url(&image).unwrap();
        let urls = vec![
            "https://example.com/a.png".to_owned(),
            big.clone(),
            big.clone(),
        ];
        let fitted = fit_inline_budget(&urls, 600_000);
        assert_eq!(fitted[0], urls[0]);
        let total: usize = fitted[1..].iter().map(String::len).sum();
        assert!(total <= 600_000, "total={total}");
        assert!(fitted[1].starts_with("data:image/png;base64,"));
        // Under budget: untouched.
        let small = vec!["data:image/png;base64,AAAA".to_owned()];
        assert_eq!(fit_inline_budget(&small, 100), small);
    }

    #[test]
    fn vision_resize_matches_dimension_and_byte_caps_and_notes_coordinates() {
        let image = noise_image(300, 150);
        let bytes = encode_png(&image).unwrap();
        let (out, mime, scale) = resize_for_vision(&bytes, "image/png", 60_000, Some(200)).unwrap();
        assert_eq!(mime, "image/png");
        assert!(out.len() <= 60_000);
        let decoded = decode_png(&out).unwrap();
        assert!(decoded.width().max(decoded.height()) <= 200);
        let scale = scale.unwrap();
        assert_eq!((scale.orig_width, scale.orig_height), (300, 150));
        assert_eq!(
            (scale.new_width, scale.new_height),
            (decoded.width(), decoded.height())
        );
        let note = build_scale_note(Some(&scale), None).unwrap();
        assert!(note.contains("downscaled from 300x150"), "{note}");
        assert!(note.contains("2.00"), "{note}");

        let crop = CropOffset {
            x: 10,
            y: 20,
            width: 50,
            height: 30,
        };
        let note = build_scale_note(None, Some(&crop)).unwrap();
        assert!(note.contains("(10, 20)"), "{note}");
        assert!(note.to_lowercase().contains("crop"), "{note}");

        // Already under both caps: original bytes unchanged, no scale info.
        let (same, _, scale) =
            resize_for_vision(&bytes, "image/png", 10_000_000, Some(2000)).unwrap();
        assert_eq!(same, bytes);
        assert!(scale.is_none());
    }

    #[test]
    fn undecodable_rasters_are_reported_cleanly() {
        let error = decode_image(b"\x89PNG\r\n\x1a\nbroken").unwrap_err();
        assert!(error.contains("PNG") || error.contains("image"), "{error}");
        assert!(decode_image(b"\xff\xd8\xffjpeg").is_err());
    }
}
