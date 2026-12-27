//! Bounded external transcoding and media-format validation seams.
//!
//! Mirrors upstream `gateway/platforms/base.py` (`transcode_to_ogg_opus`), Discord
//! `adapter_media.py` (`_ogg_opus_duration`), and the soft-dependency image normalization in
//! `tools/vision_tools_image_prep.py`. External programs are invoked through the injectable
//! [`MediaRunner`] trait so tests stay deterministic and production falls back cleanly when a
//! codec/tool is unavailable.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_tools::media::validate_image_data;

const OPUS_GRANULE_RATE: f64 = 48_000.0;

/// Output captured from one external media command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRunOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Synchronous process seam for ffmpeg / SVG rasterizers.
pub trait MediaRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<MediaRunOutput, String>;
}

/// Default runner: direct argv spawn (no shell), scrubbed by the caller's explicit paths, hard
/// timeout with kill, bounded pipe reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMediaRunner;

impl MediaRunner for ProcessMediaRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<MediaRunOutput, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to start {program}: {error}"))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_reader = std::thread::spawn(move || read_pipe(stdout));
        let stderr_reader = std::thread::spawn(move || read_pipe(stderr));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_reader.join();
                        let _ = stderr_reader.join();
                        return Err(format!("{program} timed out after {timeout:?}"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err(format!("{program} wait failed: {error}"));
                }
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        Ok(MediaRunOutput {
            status: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

fn read_pipe(pipe: Option<impl Read>) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    let _ = pipe.take(1024 * 1024).read_to_end(&mut bytes);
    bytes
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate a binary from env overrides, then PATH.
pub fn find_binary(env_overrides: &[&str], candidates: &[&str]) -> Option<String> {
    for name in env_overrides {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for candidate in candidates {
        if candidate.contains(std::path::MAIN_SEPARATOR) {
            if is_executable(Path::new(candidate)) {
                return Some((*candidate).to_owned());
            }
            continue;
        }
        for directory in std::env::split_paths(&path) {
            let full = directory.join(candidate);
            if is_executable(&full) {
                return Some(full.to_string_lossy().into_owned());
            }
            #[cfg(windows)]
            {
                for suffix in [".exe", ".cmd", ".bat"] {
                    let mut with_suffix = full.as_os_str().to_os_string();
                    with_suffix.push(suffix);
                    let with_suffix = PathBuf::from(with_suffix);
                    if is_executable(&with_suffix) {
                        return Some(with_suffix.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    None
}

/// Resolved external transcoding tools plus the runner used to invoke them.
#[derive(Clone)]
pub struct TranscodeTools {
    pub runner: Arc<dyn MediaRunner>,
    pub ffmpeg: Option<String>,
    pub svg_rasterizer: Option<String>,
}

impl std::fmt::Debug for TranscodeTools {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscodeTools")
            .field("ffmpeg", &self.ffmpeg)
            .field("svg_rasterizer", &self.svg_rasterizer)
            .finish_non_exhaustive()
    }
}

impl TranscodeTools {
    /// Discover `ffmpeg` (`HERMES_FFMPEG_BINARY` / `FFMPEG_BINARY`) and an SVG rasterizer
    /// (`HERMES_SVG_RASTERIZER` / `rsvg-convert` / `inkscape`). Missing tools stay `None`.
    pub fn discover() -> Self {
        Self {
            runner: Arc::new(ProcessMediaRunner),
            ffmpeg: find_binary(&["HERMES_FFMPEG_BINARY", "FFMPEG_BINARY"], &["ffmpeg"]),
            svg_rasterizer: find_binary(&["HERMES_SVG_RASTERIZER"], &["rsvg-convert", "inkscape"]),
        }
    }

    #[cfg(test)]
    pub fn with_runner(runner: Arc<dyn MediaRunner>) -> Self {
        Self {
            runner,
            ffmpeg: Some("ffmpeg".to_owned()),
            svg_rasterizer: Some("rsvg-convert".to_owned()),
        }
    }
}

/// Playback seconds of an Ogg/Opus stream (last page granule minus OpusHead pre-skip), or `None`
/// when the bytes are not Ogg/Opus or the stream is malformed.
pub fn ogg_opus_duration(data: &[u8]) -> Option<f64> {
    if data.len() < 27 || &data[..4] != b"OggS" {
        return None;
    }
    let segments = *data.get(26)? as usize;
    let head = 27usize.checked_add(segments)?;
    if head.checked_add(12)? > data.len() || &data[head..head + 8] != b"OpusHead" {
        return None;
    }
    let pre_skip = u16::from_le_bytes([data[head + 10], data[head + 11]]) as i64;
    let mut granule: Option<i64> = None;
    let mut pos = 0usize;
    while data.len() >= pos + 27 && &data[pos..pos + 4] == b"OggS" {
        let segment_count = data[pos + 26] as usize;
        let table_start = pos + 27;
        let body_start = table_start.checked_add(segment_count)?;
        if body_start > data.len() {
            break;
        }
        let body_len: usize = data[table_start..body_start]
            .iter()
            .map(|value| *value as usize)
            .sum();
        let page_granule = i64::from_le_bytes(data[pos + 6..pos + 14].try_into().ok()?);
        if page_granule != -1 {
            granule = Some(page_granule);
        }
        let next = body_start.checked_add(body_len)?;
        if next <= pos || next > data.len() {
            break;
        }
        pos = next;
    }
    let granule = granule?;
    let seconds = (granule - pre_skip) as f64 / OPUS_GRANULE_RATE;
    (seconds > 0.0).then_some(seconds)
}

fn unique_temp_path(extension: &str) -> PathBuf {
    let directory = std::env::temp_dir();
    let stem = uuid::Uuid::new_v4().simple().to_string();
    directory.join(format!("voice_transcode_{stem}.{extension}"))
}

fn cleanup(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Best-effort ffmpeg transcode to Ogg/Opus (voip-tuned) through an injectable runner.
///
/// Returns the written `.ogg` path (a new temp file unless `output_path` is given; caller cleans
/// up) or `None` when ffmpeg is missing/fails. `output_path` may equal `input_path` (in-place
/// container repair): encoding goes through a sidecar so a failed run never truncates the source.
pub fn transcode_audio_to_ogg_opus_with_tools(
    tools: &TranscodeTools,
    input_path: &Path,
    output_path: Option<&Path>,
    bitrate: &str,
    timeout: Duration,
) -> Option<PathBuf> {
    let ffmpeg = tools.ffmpeg.as_deref()?;
    let owned_output;
    let ogg_path = match output_path {
        Some(path) => path,
        None => {
            owned_output = unique_temp_path("ogg");
            &owned_output
        }
    };
    let in_place = fs::canonicalize(input_path)
        .ok()
        .zip(fs::canonicalize(ogg_path).ok())
        .is_some_and(|(left, right)| left == right)
        || input_path == ogg_path;
    let work_path = if in_place {
        let mut name = ogg_path.as_os_str().to_os_string();
        name.push(".tmp.ogg");
        PathBuf::from(name)
    } else {
        ogg_path.to_path_buf()
    };
    if let Some(parent) = work_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let args: Vec<String> = vec![
        "-v".to_owned(),
        "error".to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input_path.display().to_string(),
        "-acodec".to_owned(),
        "libopus".to_owned(),
        "-ac".to_owned(),
        "1".to_owned(),
        "-b:a".to_owned(),
        bitrate.to_owned(),
        "-vbr".to_owned(),
        "on".to_owned(),
        "-application".to_owned(),
        "voip".to_owned(),
        "-compression_level".to_owned(),
        "10".to_owned(),
        "-f".to_owned(),
        "ogg".to_owned(),
        work_path.display().to_string(),
    ];
    let succeeded = match tools.runner.run(ffmpeg, &args, timeout) {
        Ok(output) if output.status == 0 => fs::metadata(&work_path)
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false),
        Ok(_) | Err(_) => false,
    };
    if succeeded {
        if in_place && fs::rename(&work_path, ogg_path).is_err() {
            cleanup(&work_path);
            return None;
        }
        Some(ogg_path.to_path_buf())
    } else {
        cleanup(&work_path);
        if output_path.is_none() {
            cleanup(ogg_path);
        }
        None
    }
}

/// Transcode in-memory audio bytes (remote downloads, attachments) to Ogg/Opus, staging through
/// bounded temp files and cleaning both sides up.
pub fn transcode_audio_bytes_to_ogg_opus_with_tools(
    tools: &TranscodeTools,
    bytes: &[u8],
    extension: &str,
    bitrate: &str,
    timeout: Duration,
) -> Option<Vec<u8>> {
    tools.ffmpeg.as_deref()?;
    if bytes.is_empty() {
        return None;
    }
    let extension: String = extension
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>();
    let extension = if extension.is_empty() {
        "bin".to_owned()
    } else {
        extension.to_ascii_lowercase()
    };
    let stem = uuid::Uuid::new_v4().simple().to_string();
    let input = std::env::temp_dir().join(format!("media_audio_in_{stem}.{extension}"));
    let output = std::env::temp_dir().join(format!("media_audio_out_{stem}.ogg"));
    fs::write(&input, bytes).ok()?;
    let produced =
        transcode_audio_to_ogg_opus_with_tools(tools, &input, Some(&output), bitrate, timeout);
    let result = produced.as_deref().and_then(|path| fs::read(path).ok());
    cleanup(&input);
    cleanup(&output);
    result
}

/// Discover tools and transcode audio to Ogg/Opus with upstream's default 32k voip settings.
pub fn transcode_audio_to_ogg_opus(input_path: &Path) -> Option<PathBuf> {
    transcode_audio_to_ogg_opus_with_tools(
        &TranscodeTools::discover(),
        input_path,
        None,
        "32k",
        Duration::from_secs(60),
    )
}

fn transcode_image_to_png_with_error(
    tools: &TranscodeTools,
    data: &[u8],
    mime: &str,
) -> Result<Vec<u8>, String> {
    validate_image_data(data, mime)?;
    let extension = match mime {
        "image/heic" => "heic",
        "image/avif" => "avif",
        "image/tiff" => "tiff",
        "image/svg+xml" => "svg",
        _ => return Err(format!("{mime} is not a guarded image format")),
    };
    let stem = uuid::Uuid::new_v4().simple().to_string();
    let directory = std::env::temp_dir();
    let input_path = directory.join(format!("media_transcode_{stem}.{extension}"));
    let output_path = directory.join(format!("media_transcode_{stem}.png"));
    fs::write(&input_path, data)
        .map_err(|error| format!("stage image transcode input: {error}"))?;
    let result = (|| -> Result<Vec<u8>, String> {
        if mime == "image/svg+xml" {
            let Some(rasterizer) = tools.svg_rasterizer.as_deref() else {
                return Err(
                    "SVG transcoding is not supported: no SVG rasterizer is installed (configure HERMES_SVG_RASTERIZER, rsvg-convert or inkscape)".to_owned(),
                );
            };
            let args = if rasterizer.to_ascii_lowercase().contains("inkscape") {
                vec![
                    input_path.display().to_string(),
                    "--export-type=png".to_owned(),
                    format!("--export-filename={}", output_path.display()),
                ]
            } else {
                vec![
                    "-o".to_owned(),
                    output_path.display().to_string(),
                    input_path.display().to_string(),
                ]
            };
            let output = tools
                .runner
                .run(rasterizer, &args, Duration::from_secs(30))
                .map_err(|error| format!("SVG rasterizer failed: {error}"))?;
            if output.status != 0 {
                return Err(format!(
                    "SVG rasterizer exited with status {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                        .chars()
                        .take(200)
                        .collect::<String>()
                ));
            }
        } else {
            let Some(ffmpeg) = tools.ffmpeg.as_deref() else {
                return Err(format!(
                    "{mime} transcoding is not supported: ffmpeg is not installed (configure HERMES_FFMPEG_BINARY)"
                ));
            };
            let args = vec![
                "-v".to_owned(),
                "error".to_owned(),
                "-y".to_owned(),
                "-i".to_owned(),
                input_path.display().to_string(),
                "-frames:v".to_owned(),
                "1".to_owned(),
                output_path.display().to_string(),
            ];
            let output = tools
                .runner
                .run(ffmpeg, &args, Duration::from_secs(60))
                .map_err(|error| format!("ffmpeg image transcode failed: {error}"))?;
            if output.status != 0 {
                return Err(format!(
                    "ffmpeg image transcode exited with status {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                        .chars()
                        .take(200)
                        .collect::<String>()
                ));
            }
        }
        let bytes =
            fs::read(&output_path).map_err(|error| format!("transcoded image missing: {error}"))?;
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("transcoded image is not a PNG".to_owned());
        }
        Ok(bytes)
    })();
    cleanup(&input_path);
    cleanup(&output_path);
    result
}

/// Bounded transcode of HEIC/AVIF/TIFF/SVG to PNG through discovered ffmpeg/rasterizer tools.
pub fn transcode_image_with_tools(
    tools: &TranscodeTools,
    data: &[u8],
    mime: &str,
) -> Result<Vec<u8>, String> {
    transcode_image_to_png_with_error(tools, data, mime)
}

/// Bounded transcode using discovered tools (returns an error when no codec is available).
pub fn transcode_image_to_png_bounded(data: &[u8], mime: &str) -> Result<Vec<u8>, String> {
    let tools = TranscodeTools::discover();
    transcode_image_to_png_with_error(&tools, data, mime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_tools::media::{validate_svg, validate_tiff};
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        fail: bool,
        output: Option<Vec<u8>>,
    }

    impl MediaRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
            _timeout: Duration,
        ) -> Result<MediaRunOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            if self.fail {
                return Ok(MediaRunOutput {
                    status: 1,
                    stdout: Vec::new(),
                    stderr: b"boom".to_vec(),
                });
            }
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
            if let Some(output) = &self.output {
                fs::write(target, output).unwrap();
            } else {
                let bytes = if args.iter().any(|arg| arg == "libopus") {
                    ogg_opus_sample(2.0)
                } else {
                    b"\x89PNG\r\n\x1a\npng".to_vec()
                };
                fs::write(target, bytes).unwrap();
            }
            Ok(MediaRunOutput {
                status: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    fn ogg_opus_sample(seconds: f64) -> Vec<u8> {
        fn page(header_type: u8, granule: u64, seq: u32, packet: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(b"OggS");
            out.push(0);
            out.push(header_type);
            out.extend_from_slice(&granule.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&seq.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.push(1);
            out.push(packet.len() as u8);
            out.extend_from_slice(packet);
            out
        }
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.extend_from_slice(&[1, 1]);
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&48000u32.to_le_bytes());
        head.extend_from_slice(&[0, 0, 0]);
        let mut out = page(2, 0, 0, &head);
        out.extend_from_slice(&page(4, (seconds * 48000.0) as u64 + 312, 1, &[0xfc; 8]));
        out
    }

    #[test]
    fn svg_validation_accepts_safe_markup_and_rejects_active_content() {
        assert!(
            validate_svg(
                br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="1" height="1"/></svg>"#
            )
            .is_ok()
        );
        assert!(validate_svg(b"<html><body>login</body></html>").is_err());
        assert!(validate_svg(b"<svg><script>alert(1)</script></svg>").is_err());
        assert!(validate_svg(b"<svg onload=\"alert(1)\"></svg>").is_err());
        assert!(validate_svg(b"<svg><image href=\"https://evil.example/x\"/></svg>").is_err());
        assert!(
            validate_svg(
                b"<!DOCTYPE svg [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><svg></svg>"
            )
            .is_err()
        );
        assert!(validate_svg(b"<svg><foreignObject></foreignObject></svg>").is_err());
        assert!(validate_svg(b"<svg><a href=\"javascript:alert(1)\">x</a></svg>").is_err());
        assert!(validate_svg(b"<svg><rect></svg>").is_ok());
    }

    fn minimal_tiff() -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        data.extend_from_slice(&42u16.to_le_bytes());
        data.extend_from_slice(&8u32.to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        for tag in [256u16, 257u16] {
            data.extend_from_slice(&tag.to_le_bytes());
            data.extend_from_slice(&3u16.to_le_bytes());
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&1u32.to_le_bytes());
        }
        data.extend_from_slice(&0u32.to_le_bytes());
        data
    }

    #[test]
    fn tiff_validation_checks_header_ifd_bounds_and_dimension_tags() {
        let tiff = minimal_tiff();
        assert!(validate_tiff(&tiff).is_ok());
        assert!(validate_tiff(b"II*\0").is_err());
        assert!(validate_tiff(b"XX*\0\x08\0\0\0").is_err());
        let mut bad_offset = tiff.clone();
        bad_offset[4..8].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert!(validate_tiff(&bad_offset).is_err());
        let mut truncated = tiff.clone();
        truncated.truncate(tiff.len() - 6);
        assert!(validate_tiff(&truncated).is_err());
        let mut malformed = tiff;
        malformed[10..12].copy_from_slice(&0xffffu16.to_le_bytes());
        assert!(validate_tiff(&malformed).is_err());
    }

    #[test]
    fn ogg_opus_duration_reads_page_granules_and_ignores_packet_bytes() {
        let sample = ogg_opus_sample(3.0);
        let duration = ogg_opus_duration(&sample).unwrap();
        assert!((duration - 3.0).abs() < 0.001, "{duration}");
        assert_eq!(ogg_opus_duration(b"not ogg"), None);
        assert_eq!(ogg_opus_duration(b"OggSshort"), None);
        // An "OggS" byte run inside a packet must not be parsed as a page header.
        let mut embedded = ogg_opus_sample(2.5);
        embedded.extend_from_slice(b"OggS\x00\x00");
        let duration = ogg_opus_duration(&embedded).unwrap();
        assert!((duration - 2.5).abs() < 0.001, "{duration}");
    }

    #[test]
    fn image_transcode_invokes_ffmpeg_and_rasterizer_with_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeRunner::default());
        let tools = TranscodeTools::with_runner(runner.clone());
        let tiff = minimal_tiff();
        let png = transcode_image_with_tools(&tools, &tiff, "image/tiff").unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "ffmpeg");
        assert!(calls[0].1.iter().any(|arg| arg == "-frames:v"));
        assert!(calls[0].1.last().unwrap().ends_with(".png"));
        drop(calls);

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>";
        let png = transcode_image_with_tools(&tools, svg, "image/svg+xml").unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "rsvg-convert");
        assert!(calls[1].1.iter().any(|arg| arg == "-o"));
        drop(calls);

        // No tools -> codec-specific guidance, explicit error.
        let missing = TranscodeTools {
            runner: Arc::new(FakeRunner::default()),
            ffmpeg: None,
            svg_rasterizer: None,
        };
        let error =
            transcode_image_with_tools(&missing, &minimal_tiff(), "image/tiff").unwrap_err();
        assert!(error.contains("not supported"), "{error}");
        let error =
            transcode_image_with_tools(&missing, b"<svg></svg>", "image/svg+xml").unwrap_err();
        assert!(error.contains("not supported"), "{error}");
        // Temp files are cleaned up.
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn voice_transcode_builds_voip_args_and_cleans_up_failures() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("reply.mp3");
        fs::write(&input, b"ID3fake").unwrap();
        let output = temp.path().join("voice.ogg");
        let runner = Arc::new(FakeRunner::default());
        let tools = TranscodeTools::with_runner(runner.clone());
        let produced = transcode_audio_to_ogg_opus_with_tools(
            &tools,
            &input,
            Some(&output),
            "48k",
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(produced, output);
        assert!(output.is_file());
        let calls = runner.calls.lock().unwrap();
        let (program, args) = &calls[0];
        assert_eq!(program, "ffmpeg");
        for expected in [
            "libopus",
            "48k",
            "voip",
            "10",
            "ogg",
            "-compression_level",
            "-application",
        ] {
            assert!(args.iter().any(|arg| arg == expected), "{args:?}");
        }
        assert_eq!(args.last().unwrap(), &output.display().to_string());
        drop(calls);

        // In-place repair goes through a sidecar and never truncates on failure.
        let failed_runner = Arc::new(FakeRunner {
            fail: true,
            ..FakeRunner::default()
        });
        let failed_tools = TranscodeTools::with_runner(failed_runner);
        assert!(
            transcode_audio_to_ogg_opus_with_tools(
                &failed_tools,
                &input,
                Some(&input),
                "32k",
                Duration::from_secs(30),
            )
            .is_none()
        );
        assert_eq!(fs::read(&input).unwrap(), b"ID3fake");
        let mut names: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["reply.mp3", "voice.ogg"]);

        // Missing ffmpeg returns None immediately.
        let no_ffmpeg = TranscodeTools {
            runner: Arc::new(FakeRunner::default()),
            ffmpeg: None,
            svg_rasterizer: None,
        };
        assert!(
            transcode_audio_to_ogg_opus_with_tools(
                &no_ffmpeg,
                &input,
                None,
                "32k",
                Duration::from_secs(30),
            )
            .is_none()
        );
    }
}
