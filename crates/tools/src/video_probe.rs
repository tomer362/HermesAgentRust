//! Bounded video container metadata parsing and frame-extraction command seam.
//!
//! Parses ISO-BMFF (`ftyp` / `moov` / `mvhd` / `tkhd` / `stsd`) and WebM/Matroska (`Duration`,
//! `PixelWidth` / `PixelHeight`) headers without a native media dependency, and extracts still
//! frames through the injectable [`CommandRunner`] (`ffmpeg` in production, deterministic fakes
//! in tests). Video inputs remain validated by `crate::media` before reaching this module.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::command_runner::{CommandError, CommandRunner, child_env};
use crate::media;
use crate::speech_command::quote_command_placeholder;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoMetadata {
    pub container: Option<String>,
    pub major_brand: Option<String>,
    pub duration_seconds: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codec: Option<String>,
}

impl VideoMetadata {
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        if let Some(container) = &self.container {
            map.insert("container".to_owned(), serde_json::json!(container));
        }
        if let Some(brand) = &self.major_brand {
            map.insert("major_brand".to_owned(), serde_json::json!(brand));
        }
        if let Some(duration) = self.duration_seconds {
            map.insert("duration_seconds".to_owned(), serde_json::json!(duration));
        }
        if let Some(width) = self.width {
            map.insert("width".to_owned(), serde_json::json!(width));
        }
        if let Some(height) = self.height {
            map.insert("height".to_owned(), serde_json::json!(height));
        }
        if let Some(codec) = &self.codec {
            map.insert("codec".to_owned(), serde_json::json!(codec));
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Mp4Box<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|slice| u32::from_be_bytes(slice.try_into().unwrap()))
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    data.get(offset..offset + 8)
        .map(|slice| u64::from_be_bytes(slice.try_into().unwrap()))
}

fn mp4_boxes(data: &[u8]) -> Vec<Mp4Box<'_>> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    let limit = data.len();
    let mut guard = 0usize;
    while offset + 8 <= limit && guard < 4096 {
        guard += 1;
        let size32 = read_u32(data, offset).unwrap_or(0) as usize;
        let kind: [u8; 4] = [
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ];
        let header_len;
        let box_size;
        if size32 == 1 {
            let Some(size64) = read_u64(data, offset + 8) else {
                break;
            };
            if size64 < 16 || size64 > usize::MAX as u64 {
                break;
            }
            header_len = 16usize;
            box_size = size64 as usize;
        } else if size32 == 0 {
            header_len = 8;
            box_size = limit - offset;
        } else {
            if size32 < 8 {
                break;
            }
            header_len = 8;
            box_size = size32;
        }
        if box_size < header_len || offset + box_size > limit {
            break;
        }
        boxes.push(Mp4Box {
            kind,
            payload: &data[offset + header_len..offset + box_size],
        });
        offset += box_size;
    }
    boxes
}

fn parse_tkhd(payload: &[u8], metadata: &mut VideoMetadata) {
    let Some(version) = payload.first().copied() else {
        return;
    };
    let (width_offset, height_offset) = if version == 1 {
        (88usize, 92usize)
    } else {
        (76usize, 80usize)
    };
    if let (Some(width), Some(height)) = (
        read_u32(payload, width_offset),
        read_u32(payload, height_offset),
    ) {
        let width = width >> 16;
        let height = height >> 16;
        if width > 0 && metadata.width.is_none() {
            metadata.width = Some(width);
        }
        if height > 0 && metadata.height.is_none() {
            metadata.height = Some(height);
        }
    }
}

fn parse_mvhd(payload: &[u8], metadata: &mut VideoMetadata) {
    let Some(version) = payload.first().copied() else {
        return;
    };
    let (timescale, duration) = if version == 1 {
        (read_u32(payload, 20), read_u64(payload, 24))
    } else {
        (read_u32(payload, 12), read_u32(payload, 16).map(u64::from))
    };
    if let (Some(timescale), Some(duration)) = (timescale, duration)
        && timescale > 0
    {
        metadata.duration_seconds = Some(duration as f64 / timescale as f64);
    }
}

fn parse_stsd(payload: &[u8], metadata: &mut VideoMetadata) {
    // FullBox version/flags (4) + entry_count (4) + first entry size (4) + entry type (4).
    if payload.len() >= 16
        && let Ok(codec) = std::str::from_utf8(&payload[12..16])
        && codec.chars().all(|ch| ch.is_ascii_graphic())
        && metadata.codec.is_none()
    {
        metadata.codec = Some(codec.to_owned());
    }
}

fn walk_mp4_boxes(boxes: &[Mp4Box<'_>], metadata: &mut VideoMetadata, depth: usize) {
    if depth > 8 {
        return;
    }
    for item in boxes {
        match &item.kind {
            b"ftyp" => {
                if item.payload.len() >= 4
                    && let Ok(brand) = std::str::from_utf8(&item.payload[..4])
                {
                    let brand = brand.trim().to_owned();
                    metadata.major_brand = Some(brand.clone());
                    metadata.container = Some(if brand == "qt" {
                        "mov".to_owned()
                    } else {
                        "mp4".to_owned()
                    });
                }
            }
            b"mvhd" => parse_mvhd(item.payload, metadata),
            b"tkhd" => parse_tkhd(item.payload, metadata),
            b"stsd" => parse_stsd(item.payload, metadata),
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"udta" => {
                let children = mp4_boxes(item.payload);
                walk_mp4_boxes(&children, metadata, depth + 1);
            }
            _ => {}
        }
    }
}

fn read_ebml_vint(data: &[u8], offset: &mut usize, keep_marker: bool) -> Option<u64> {
    let first = *data.get(*offset)?;
    if first == 0 {
        return None;
    }
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || *offset + length > data.len() {
        return None;
    }
    let mut value = if keep_marker {
        first as u64
    } else {
        (first & (0xffu8 >> length)) as u64
    };
    for byte in &data[*offset + 1..*offset + length] {
        value = (value << 8) | u64::from(*byte);
    }
    *offset += length;
    Some(value)
}

fn read_ebml_uint(data: &[u8]) -> u64 {
    data.iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte))
}

fn read_ebml_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        4 => Some(f32::from_be_bytes(data.try_into().ok()?) as f64),
        8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
        _ => None,
    }
}

fn parse_ebml_slice(
    data: &[u8],
    metadata: &mut VideoMetadata,
    duration_scale: &mut u64,
    depth: usize,
) {
    if depth > 10 {
        return;
    }
    let mut offset = 0usize;
    let mut guard = 0usize;
    while offset < data.len() && guard < 4096 {
        guard += 1;
        let Some(id) = read_ebml_vint(data, &mut offset, true) else {
            break;
        };
        let Some(size) = read_ebml_vint(data, &mut offset, false) else {
            break;
        };
        let size = size as usize;
        if offset + size > data.len() {
            break;
        }
        let payload = &data[offset..offset + size];
        match id {
            0x1853_8067 | 0x1549_A966 | 0x1654_AE6B | 0xAE | 0xE0 => {
                parse_ebml_slice(payload, metadata, duration_scale, depth + 1);
            }
            0x2AD7_B1 => {
                let value = read_ebml_uint(payload);
                if value > 0 {
                    *duration_scale = value;
                }
            }
            0x4489 => {
                if let Some(duration) = read_ebml_float(payload)
                    && duration >= 0.0
                {
                    metadata.duration_seconds =
                        Some(duration * (*duration_scale as f64) / 1_000_000_000.0);
                }
            }
            0xB0 => {
                metadata.width = Some(read_ebml_uint(payload) as u32);
            }
            0xBA => {
                metadata.height = Some(read_ebml_uint(payload) as u32);
            }
            _ => {}
        }
        offset += size;
    }
}

/// Parse bounded container metadata from video bytes. Unknown containers return default
/// metadata (the video path still proceeds to the provider).
pub fn parse_video_metadata(bytes: &[u8]) -> VideoMetadata {
    let mut metadata = VideoMetadata::default();
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        metadata.container = Some("webm".to_owned());
        let mut scale = 1_000_000u64;
        parse_ebml_slice(bytes, &mut metadata, &mut scale, 0);
        return metadata;
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let boxes = mp4_boxes(bytes);
        walk_mp4_boxes(&boxes, &mut metadata, 0);
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"AVI " {
        metadata.container = Some("avi".to_owned());
    }
    metadata
}

pub const MAX_EXTRACTED_FRAMES: usize = 8;

/// Extract up to [`MAX_EXTRACTED_FRAMES`] evenly-spaced still frames through `ffmpeg` (or the
/// configured command runner). Each call writes one PNG frame into `output_dir`.
#[allow(clippy::too_many_arguments)]
pub async fn extract_frames_with_runner(
    runner: &dyn CommandRunner,
    profile: &Path,
    video_path: &Path,
    duration_seconds: Option<f64>,
    count: usize,
    output_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    if count == 0 {
        return Err("frame_count must be positive".to_owned());
    }
    if count > MAX_EXTRACTED_FRAMES {
        return Err(format!(
            "frame_count supports at most {MAX_EXTRACTED_FRAMES} frames"
        ));
    }
    std::fs::create_dir_all(output_dir).map_err(|error| format!("create frame dir: {error}"))?;
    let ffmpeg = media::profile_env(profile, "HERMES_FFMPEG_BINARY")
        .or_else(|| media::profile_env(profile, "FFMPEG_BINARY"))
        .unwrap_or_else(|| "ffmpeg".to_owned());
    let env = child_env(profile, &[]);
    let mut frames = Vec::with_capacity(count);
    for index in 0..count {
        let timestamp = match duration_seconds.filter(|duration| *duration > 0.0) {
            Some(duration) => (index as f64 + 0.5) * duration / count as f64,
            None => index as f64,
        };
        let output = output_dir.join(format!("frame_{:04}.png", index + 1));
        let quoted_video =
            quote_command_placeholder(&video_path.display().to_string(), None, None)?;
        let quoted_output = quote_command_placeholder(&output.display().to_string(), None, None)?;
        let ffmpeg_quoted = quote_command_placeholder(&ffmpeg, None, None)?;
        let command = format!(
            "{ffmpeg_quoted} -hide_banner -loglevel error -ss {timestamp:.3} -i {quoted_video} -frames:v 1 -y {quoted_output}"
        );
        runner
            .run(&command, Duration::from_secs(60), &env)
            .await
            .map_err(|error| match error {
                CommandError::TimedOut { .. } => {
                    format!("frame extraction timed out at {timestamp:.3}s")
                }
                other => format!("frame extraction failed: {}", other.message()),
            })?;
        let bytes = std::fs::read(&output)
            .map_err(|error| format!("frame extraction produced no file: {error}"))?;
        if bytes.is_empty() {
            return Err("frame extraction produced an empty frame".to_owned());
        }
        frames.push(output);
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn sample_mp4(width: u32, height: u32, duration_seconds: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&mp4_box(b"ftyp", b"mp42isom"));
        let mut mvhd = vec![0u8; 100];
        mvhd[0] = 0;
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&(duration_seconds * 1000).to_be_bytes());
        let mut tkhd = vec![0u8; 84];
        tkhd[0] = 0;
        tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());
        let mut stsd = vec![0u8; 20];
        stsd[12..16].copy_from_slice(b"avc1");
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd));
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &minf);
        let trak = mp4_box(b"trak", &[mp4_box(b"tkhd", &tkhd), mdia].concat());
        let mut moov_payload = mp4_box(b"mvhd", &mvhd);
        moov_payload.extend_from_slice(&trak);
        out.extend_from_slice(&mp4_box(b"moov", &moov_payload));
        out
    }

    #[test]
    fn parses_mp4_duration_dimensions_and_codec() {
        let bytes = sample_mp4(1920, 1080, 5);
        let metadata = parse_video_metadata(&bytes);
        assert_eq!(metadata.container.as_deref(), Some("mp4"));
        assert_eq!(metadata.major_brand.as_deref(), Some("mp42"));
        assert_eq!(metadata.duration_seconds, Some(5.0));
        assert_eq!(metadata.width, Some(1920));
        assert_eq!(metadata.height, Some(1080));
        assert_eq!(metadata.codec.as_deref(), Some("avc1"));
        let json = metadata.to_json();
        assert_eq!(json["width"], 1920);
        assert_eq!(json["duration_seconds"], 5.0);
    }

    #[test]
    fn parses_webm_ebml_duration_and_dimensions() {
        fn elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(id);
            // Single-byte size vint supports payloads below 127 bytes.
            out.push(0x80 | payload.len() as u8);
            out.extend_from_slice(payload);
            out
        }
        let info = elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &[
                elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]), // 1_000_000 ns
                elem(&[0x44, 0x89], &2500.0f32.to_be_bytes()),
            ]
            .concat(),
        );
        let video = elem(
            &[0xE0],
            &[
                elem(&[0xB0], &[0x07, 0x80]), // 1920
                elem(&[0xBA], &[0x04, 0x38]), // 1080
            ]
            .concat(),
        );
        let tracks = elem(&[0x16, 0x54, 0xAE, 0x6B], &elem(&[0xAE], &video));
        let segment = elem(&[0x18, 0x53, 0x80, 0x67], &[info, tracks].concat());
        let header = elem(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        let bytes = [header, segment].concat();
        let metadata = parse_video_metadata(&bytes);
        assert_eq!(metadata.container.as_deref(), Some("webm"));
        assert_eq!(metadata.duration_seconds, Some(2.5));
        assert_eq!(metadata.width, Some(1920));
        assert_eq!(metadata.height, Some(1080));
    }

    #[test]
    fn unknown_containers_return_default_metadata() {
        assert_eq!(
            parse_video_metadata(b"not a video"),
            VideoMetadata::default()
        );
    }

    #[tokio::test]
    async fn frame_extraction_uses_runner_and_bounds_count() {
        struct FakeFrames;
        #[async_trait::async_trait]
        impl CommandRunner for FakeFrames {
            async fn run(
                &self,
                command: &str,
                _timeout: Duration,
                _env: &std::collections::HashMap<String, String>,
            ) -> Result<crate::command_runner::CommandOutput, CommandError> {
                let output = command
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_matches('\'');
                std::fs::write(output, b"\x89PNG\r\n\x1a\nframe").unwrap();
                Ok(crate::command_runner::CommandOutput::default())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let video = temp.path().join("clip.mp4");
        std::fs::write(&video, b"x").unwrap();
        let dir = temp.path().join("frames");
        let frames =
            extract_frames_with_runner(&FakeFrames, temp.path(), &video, Some(4.0), 2, &dir)
                .await
                .unwrap();
        assert_eq!(frames.len(), 2);
        assert!(frames[0].is_file() && frames[1].is_file());
        assert!(
            extract_frames_with_runner(&FakeFrames, temp.path(), &video, None, 0, &dir)
                .await
                .unwrap_err()
                .contains("positive")
        );
        assert!(
            extract_frames_with_runner(&FakeFrames, temp.path(), &video, None, 99, &dir)
                .await
                .unwrap_err()
                .contains("at most")
        );
    }
}
