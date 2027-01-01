//! TTS delivery post-processing: audio container sniffing/repair, platform Opus conversion,
//! long-form chunk combination and delivery packing.
//!
//! Mirrors upstream `speech/synthesis/delivery.py` and the delivery section of
//! `tools/tts_tool.py`: several TTS backends write MP3/WAV bytes into a `.ogg` output path, and
//! platforms delivering native voice bubbles need real Ogg/Opus. Synthesis output is sniffed
//! once, repaired through the injectable [`AudioPostProcessor`] seam (production `ffmpeg`), then
//! chunk audio is combined and packed against the destination platform's upload limit
//! (`tts.delivery_profiles.<platform>` overrides).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::media::TtsConfig;

use crate::command_runner::{CommandRunner, child_env};
use crate::speech_command::quote_command_placeholder;

/// Platforms whose native voice-bubble delivery requires Ogg/Opus.
pub const OPUS_VOICE_PLATFORMS: [&str; 4] = ["telegram", "matrix", "whatsapp", "signal"];
/// Built-ins that emit Opus natively when asked for `.ogg`; the rest need conversion.
pub const NATIVE_OPUS_PROVIDERS: [&str; 4] = ["openai", "elevenlabs", "mistral", "gemini"];
/// Built-ins that need ffmpeg to produce Opus for voice-bubble platforms.
pub const FFMPEG_OPUS_PROVIDERS: [&str; 6] =
    ["edge", "neutts", "minimax", "xai", "kittentts", "piper"];
pub const DEFAULT_DELIVERY_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const TELEGRAM_DELIVERY_MAX_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_SAFETY_RATIO: f64 = 0.85;

const OPUS_VOICE_ARGS: &[&str] = &[
    "-acodec",
    "libopus",
    "-ac",
    "1",
    "-b:a",
    "48k",
    "-vbr",
    "on",
    "-application",
    "voip",
    "-compression_level",
    "10",
];

#[derive(Clone, Debug, PartialEq)]
pub struct AudioDeliveryProfile {
    pub platform: String,
    pub max_file_bytes: u64,
    pub safety_ratio: f64,
}

impl AudioDeliveryProfile {
    pub fn target_file_bytes(&self) -> u64 {
        ((self.max_file_bytes as f64) * self.safety_ratio)
            .floor()
            .max(1.0) as u64
    }
}

/// Resolve platform upload constraints, applying `tts.delivery_profiles.<platform>` overrides.
pub fn resolve_audio_delivery_profile(
    platform: Option<&str>,
    config: &TtsConfig,
) -> AudioDeliveryProfile {
    let key = platform.unwrap_or("default").trim().to_ascii_lowercase();
    let key = if key.is_empty() {
        "default".to_owned()
    } else {
        key
    };
    let default_max = if key == "telegram" {
        TELEGRAM_DELIVERY_MAX_BYTES
    } else {
        DEFAULT_DELIVERY_MAX_BYTES
    };
    let mut max_file_bytes = default_max;
    let mut safety_ratio = DEFAULT_SAFETY_RATIO;
    if let Some(override_cfg) = config.delivery_profiles.get(&key) {
        if let Some(value) = override_cfg.max_file_bytes.filter(|value| *value > 0) {
            max_file_bytes = value;
        }
        if let Some(value) = override_cfg
            .safety_ratio
            .filter(|value| value.is_finite() && *value > 0.0 && *value <= 1.0)
        {
            safety_ratio = value;
        }
    }
    AudioDeliveryProfile {
        platform: key,
        max_file_bytes,
        safety_ratio,
    }
}

pub fn wants_opus_voice(platform: &str) -> bool {
    OPUS_VOICE_PLATFORMS.contains(&platform.trim().to_ascii_lowercase().as_str())
}

/// Magic-byte audio/AV container detection (`speech/audio_container.py:sniff_container`).
pub fn sniff_audio_container(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        if data.len() >= 12
            && (data[8..12].eq_ignore_ascii_case(b"m4a ")
                || data[8..12].eq_ignore_ascii_case(b"m4b "))
        {
            return Some("m4a");
        }
        return Some("mp4");
    }
    if data.starts_with(b"OggS") {
        return Some("ogg");
    }
    if data.starts_with(b"fLaC") {
        return Some("flac");
    }
    if data.starts_with(b"ID3") {
        return Some("mp3");
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some("wav");
    }
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        return Some(if (data[1] & 0xF6) == 0xF0 {
            "aac"
        } else {
            "mp3"
        });
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("webm");
    }
    None
}

/// Sniff the container of an on-disk audio file, `None` when unreadable/unknown.
pub fn sniff_audio_container_file(path: &Path) -> Option<&'static str> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 12];
    let read = std::io::Read::read(&mut file, &mut head).ok()?;
    sniff_audio_container(&head[..read])
}

/// Extension matching the sniffed container, falling back to `fallback_ext`.
pub fn sniff_audio_ext(data: &[u8], fallback_ext: &str) -> String {
    let fallback = if fallback_ext.starts_with('.') {
        fallback_ext.to_owned()
    } else {
        format!(".{fallback_ext}")
    };
    match sniff_audio_container(data) {
        None => fallback,
        Some("mp4") => ".m4a".to_owned(),
        Some(container) => format!(".{container}"),
    }
}

/// Injectable audio post-processing seam (production runs `ffmpeg` through [`CommandRunner`]).
/// Tests inject deterministic fakes so no real transcoding process runs.
#[async_trait]
pub trait AudioPostProcessor: Send + Sync {
    /// Combine independently encoded chunks into `output`; `true` only when a non-empty file was
    /// produced. A failed combine leaves the original chunks valid.
    async fn concat(&self, inputs: &[PathBuf], output: &Path, voice_compatible: bool) -> bool;

    /// Convert a behind-the-scenes container mismatch into real Ogg/Opus at `output`.
    async fn convert_to_opus(&self, input: &Path, output: &Path) -> bool;
}

/// Production `ffmpeg` post-processor over the shared scrubbed command-runner seam.
#[derive(Clone)]
pub struct FfmpegAudioPostProcessor {
    profile: PathBuf,
    runner: std::sync::Arc<dyn CommandRunner>,
}

impl FfmpegAudioPostProcessor {
    pub fn new(profile: &Path, runner: std::sync::Arc<dyn CommandRunner>) -> Self {
        Self {
            profile: profile.to_owned(),
            runner,
        }
    }
}

fn shell_arg(value: &str) -> Option<String> {
    quote_command_placeholder(value, None, None).ok()
}

fn unlink_quietly(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn replace_file(temp: &Path, destination: &Path) -> bool {
    if let Some(parent) = destination.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if cfg!(windows) {
        let _ = std::fs::remove_file(destination);
    }
    std::fs::rename(temp, destination).is_ok()
}

fn nonempty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

#[async_trait]
impl AudioPostProcessor for FfmpegAudioPostProcessor {
    async fn concat(&self, inputs: &[PathBuf], output: &Path, voice_compatible: bool) -> bool {
        if inputs.is_empty() {
            return false;
        }
        if inputs.len() == 1 {
            let source = &inputs[0];
            if std::path::absolute(source).ok() != std::path::absolute(output).ok() {
                if let Some(parent) = output.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                return std::fs::copy(source, output).is_ok_and(|bytes| bytes > 0);
            }
            return nonempty_file(source);
        }
        let destination = output.to_path_buf();
        if let Some(parent) = destination.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let stem = destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio");
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let concat_path = destination.with_file_name(format!(".{stem}.{uuid}.concat.txt"));
        let extension = destination
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        let suffix = if extension.is_empty() {
            String::new()
        } else {
            format!(".combining.{extension}")
        };
        let temp_name = if extension.is_empty() {
            format!(".{stem}.{uuid}.combining")
        } else {
            format!(
                ".{}.{uuid}{suffix}",
                destination
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or("audio")
            )
        };
        let temp_output = destination.with_file_name(temp_name);
        let entries: String = inputs
            .iter()
            .map(|path| {
                let absolute = std::path::absolute(path).unwrap_or_else(|_| path.clone());
                let text = absolute.to_string_lossy().replace('\'', "'\\''");
                format!("file '{text}'\n")
            })
            .collect();
        if std::fs::write(&concat_path, entries).is_err() {
            return false;
        }
        let mut args: Vec<String> = vec![
            "ffmpeg".to_owned(),
            "-y".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-f".to_owned(),
            "concat".to_owned(),
            "-safe".to_owned(),
            "0".to_owned(),
            "-i".to_owned(),
        ];
        let Some(list_arg) = shell_arg(&concat_path.to_string_lossy()) else {
            unlink_quietly(&concat_path);
            return false;
        };
        args.push(list_arg);
        args.push("-vn".to_owned());
        let suffix_lower = format!(".{extension}").to_ascii_lowercase();
        if voice_compatible || suffix_lower == ".ogg" || suffix_lower == ".opus" {
            args.extend(
                ["-c:a", "libopus", "-ac", "1", "-b:a", "64k", "-vbr", "off"]
                    .iter()
                    .map(|value| (*value).to_owned()),
            );
        } else if suffix_lower == ".mp3"
            && inputs.iter().all(|path| {
                path.extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("mp3"))
            })
        {
            args.extend(["-c:a", "copy"].iter().map(|value| (*value).to_owned()));
        }
        let Some(output_arg) = shell_arg(&temp_output.to_string_lossy()) else {
            unlink_quietly(&concat_path);
            return false;
        };
        args.push(output_arg);
        let command = args.join(" ");
        let env = child_env(&self.profile, &[]);
        let result = self
            .runner
            .run(&command, Duration::from_secs(120), &env)
            .await;
        let ok = result.is_ok()
            && nonempty_file(&temp_output)
            && replace_file(&temp_output, &destination);
        unlink_quietly(&concat_path);
        if !ok {
            unlink_quietly(&temp_output);
        }
        ok
    }

    async fn convert_to_opus(&self, input: &Path, output: &Path) -> bool {
        if let Some(parent) = output.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let stem = output
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("audio");
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let temp_output = output.with_file_name(format!(".{stem}.{uuid}.opus.ogg"));
        let (Some(input_arg), Some(output_arg)) = (
            shell_arg(&input.to_string_lossy()),
            shell_arg(&temp_output.to_string_lossy()),
        ) else {
            return false;
        };
        let mut args = vec![
            "ffmpeg".to_owned(),
            "-y".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-i".to_owned(),
            input_arg,
        ];
        args.extend(OPUS_VOICE_ARGS.iter().map(|value| (*value).to_owned()));
        args.push(output_arg);
        let command = args.join(" ");
        let env = child_env(&self.profile, &[]);
        let result = self
            .runner
            .run(&command, Duration::from_secs(30), &env)
            .await;
        let ok =
            result.is_ok() && nonempty_file(&temp_output) && replace_file(&temp_output, output);
        if !ok {
            unlink_quietly(&temp_output);
        }
        ok
    }
}

fn is_ogg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ogg"))
}

/// Ensure a `.ogg` path really holds Ogg: transcode in place through the injected processor when
/// the backend wrote another container, else rename to the sniffed real extension so platforms
/// get an honest file instead of a 0-second voice bubble.
pub async fn repair_ogg_container(path: &Path, processor: &dyn AudioPostProcessor) -> PathBuf {
    if !is_ogg_path(path) {
        return path.to_path_buf();
    }
    match sniff_audio_container_file(path) {
        None | Some("ogg") => path.to_path_buf(),
        Some(container) => {
            if processor.convert_to_opus(path, path).await {
                return path.to_path_buf();
            }
            let honest = path.with_extension(container);
            if std::fs::rename(path, &honest).is_ok() {
                honest
            } else {
                path.to_path_buf()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceDeliveryKind {
    Builtin,
    Command { voice_compatible: bool },
    Plugin { voice_compatible: bool },
}

/// Voice-bubble eligibility (`_finalize_voice_delivery`): command/plugin providers are documents
/// unless they opt in via `voice_compatible`; native-Opus built-ins qualify when the platform
/// wants Opus and they wrote `.ogg`; MP3/WAV built-ins are converted only when needed.
pub async fn finalize_voice_delivery(
    path: PathBuf,
    provider: &str,
    kind: VoiceDeliveryKind,
    want_opus: bool,
    processor: &dyn AudioPostProcessor,
) -> (PathBuf, bool) {
    let provider_key = provider.trim().to_ascii_lowercase();
    match kind {
        VoiceDeliveryKind::Builtin => {
            if want_opus
                && FFMPEG_OPUS_PROVIDERS.contains(&provider_key.as_str())
                && !is_ogg_path(&path)
            {
                let opus = path.with_extension("ogg");
                if processor.convert_to_opus(&path, &opus).await {
                    return (opus, true);
                }
                return (path, false);
            }
            let native = NATIVE_OPUS_PROVIDERS.contains(&provider_key.as_str());
            let compatible = native && want_opus && is_ogg_path(&path);
            (path, compatible)
        }
        VoiceDeliveryKind::Command { voice_compatible }
        | VoiceDeliveryKind::Plugin { voice_compatible } => {
            if !voice_compatible {
                return (path, false);
            }
            if is_ogg_path(&path) {
                return (path, true);
            }
            if !want_opus {
                // Legacy opt-in behavior on non-Opus platforms: attach the produced file as-is.
                return (path, true);
            }
            let opus = path.with_extension("ogg");
            let compatible = is_ogg_path(&opus);
            if processor.convert_to_opus(&path, &opus).await {
                (opus, compatible)
            } else {
                (path, false)
            }
        }
    }
}

/// Group final-encoded chunks under the delivery target; never mixes suffixes.
pub fn pack_audio_files_for_delivery(
    audio_paths: &[PathBuf],
    profile: &AudioDeliveryProfile,
) -> Result<Vec<Vec<PathBuf>>, String> {
    let mut groups: Vec<Vec<PathBuf>> = Vec::new();
    let mut current: Vec<PathBuf> = Vec::new();
    let mut current_size: u64 = 0;
    let mut current_suffix = String::new();
    for path in audio_paths {
        let size = std::fs::metadata(path)
            .map_err(|error| format!("stat {}: {error}", path.display()))?
            .len();
        let suffix = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        if !current.is_empty()
            && (current_size + size > profile.target_file_bytes() || suffix != current_suffix)
        {
            groups.push(std::mem::take(&mut current));
            current_size = 0;
        }
        current.push(path.clone());
        current_size += size;
        current_suffix = suffix;
    }
    if !current.is_empty() {
        groups.push(current);
    }
    Ok(groups)
}

/// Pack final-encoded chunks under the platform hard limit -> `(final_paths, combined_any)`.
///
/// Groups are packed against the conservative target, then each combined artifact is checked at
/// its real size; an over-limit group is split in half and retried. A failed combine returns the
/// constituent files separately. A single chunk above the hard limit fails closed.
pub async fn build_audio_delivery_files(
    audio_paths: &[PathBuf],
    output_path: &Path,
    profile: &AudioDeliveryProfile,
    voice_compatible: bool,
    processor: &dyn AudioPostProcessor,
) -> Result<(Vec<PathBuf>, bool), String> {
    if audio_paths.is_empty() {
        return Err("No final-encoded TTS audio chunks".to_owned());
    }
    for path in audio_paths {
        let size = std::fs::metadata(path)
            .map_err(|error| format!("stat {}: {error}", path.display()))?
            .len();
        if size > profile.max_file_bytes {
            return Err(format!(
                "Final-encoded TTS chunk exceeds {} delivery limit ({} > {} bytes): {}",
                profile.platform,
                size,
                profile.max_file_bytes,
                path.display()
            ));
        }
    }
    let base = output_path.to_path_buf();
    let mut scratch_outputs: Vec<PathBuf> = Vec::new();
    let mut combined_any = false;
    let mut combine_index = 0usize;
    let groups = pack_audio_files_for_delivery(audio_paths, profile)?;
    let mut pending: VecDeque<Vec<PathBuf>> = groups.into();
    let mut packed: Vec<PathBuf> = Vec::new();
    while let Some(group) = pending.pop_front() {
        if group.len() == 1 {
            packed.push(group[0].clone());
            continue;
        }
        combine_index += 1;
        let stem = base
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("audio");
        let extension = base
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let name = if extension.is_empty() {
            format!(".{stem}.delivery{combine_index:03}.{uuid}")
        } else {
            format!(".{stem}.delivery{combine_index:03}.{uuid}.{extension}")
        };
        let scratch = base.with_file_name(name);
        if !processor.concat(&group, &scratch, voice_compatible).await {
            packed.extend(group);
            continue;
        }
        scratch_outputs.push(scratch.clone());
        let size = std::fs::metadata(&scratch)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if size > 0 && size <= profile.max_file_bytes {
            combined_any = true;
            packed.push(scratch);
        } else {
            unlink_quietly(&scratch);
            let midpoint = (group.len() / 2).max(1);
            let second = group[midpoint..].to_vec();
            let first = group[..midpoint].to_vec();
            pending.push_front(second);
            pending.push_front(first);
        }
    }
    let mut final_paths: Vec<PathBuf> = Vec::new();
    for (index, source) in packed.iter().enumerate() {
        let destination = if packed.len() > 1 {
            let stem = base
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("audio");
            let extension = source
                .extension()
                .and_then(|value| value.to_str())
                .or_else(|| base.extension().and_then(|value| value.to_str()))
                .unwrap_or("mp3");
            base.with_file_name(format!("{stem}.part{:02}.{extension}", index + 1))
        } else {
            base.clone()
        };
        if std::path::absolute(source).ok() != std::path::absolute(&destination).ok() {
            if let Some(parent) = destination.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if cfg!(windows) {
                let _ = std::fs::remove_file(&destination);
            }
            if let Err(error) = std::fs::rename(source, &destination) {
                for scratch in &scratch_outputs {
                    if !final_paths.contains(scratch) {
                        unlink_quietly(scratch);
                    }
                }
                return Err(format!(
                    "move TTS deliverable {}: {error}",
                    destination.display()
                ));
            }
        }
        let size = std::fs::metadata(&destination)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if size > profile.max_file_bytes {
            for scratch in &scratch_outputs {
                if !final_paths.contains(scratch) {
                    unlink_quietly(scratch);
                }
            }
            return Err(format!(
                "Final TTS deliverable exceeds {} delivery limit: {}",
                profile.platform,
                destination.display()
            ));
        }
        final_paths.push(destination);
    }
    for scratch in &scratch_outputs {
        if !final_paths.contains(scratch) {
            unlink_quietly(scratch);
        }
    }
    Ok((final_paths, combined_any))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_container_magic_bytes_and_extensions() {
        assert_eq!(sniff_audio_container(b"OggS\x00\x02rest"), Some("ogg"));
        assert_eq!(
            sniff_audio_container(b"ID3\x04\x00\x00\x00\x00\x00\x00rest"),
            Some("mp3")
        );
        assert_eq!(sniff_audio_container(b"\xff\xfb\x90\x00rest"), Some("mp3"));
        assert_eq!(sniff_audio_container(b"\xff\xf1\x90\x00rest"), Some("aac"));
        assert_eq!(sniff_audio_container(b"fLaCrest"), Some("flac"));
        assert_eq!(
            sniff_audio_container(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            Some("wav")
        );
        assert_eq!(
            sniff_audio_container(b"\x00\x00\x00\x18ftypM4A rest"),
            Some("m4a")
        );
        assert_eq!(
            sniff_audio_container(b"\x00\x00\x00\x18ftypmp42rest"),
            Some("mp4")
        );
        assert_eq!(sniff_audio_container(b"\x00\x01\x02\x03"), None);
        assert_eq!(sniff_audio_ext(b"OggSrest", ".mp3"), ".ogg");
        assert_eq!(sniff_audio_ext(b"\x00\x00\x00\x18ftypmp42", ".ogg"), ".m4a");
        assert_eq!(sniff_audio_ext(b"junk", "ogg"), ".ogg");
    }

    #[test]
    fn delivery_profile_defaults_and_overrides() {
        let mut config = TtsConfig::default();
        let default = resolve_audio_delivery_profile(None, &config);
        assert_eq!(default.platform, "default");
        assert_eq!(default.max_file_bytes, DEFAULT_DELIVERY_MAX_BYTES);
        assert_eq!(default.target_file_bytes(), 8_912_896);
        let telegram = resolve_audio_delivery_profile(Some("Telegram"), &config);
        assert_eq!(telegram.platform, "telegram");
        assert_eq!(telegram.max_file_bytes, TELEGRAM_DELIVERY_MAX_BYTES);
        config.delivery_profiles.insert(
            "discord".to_owned(),
            hermes_config::media::TtsDeliveryProfileConfig {
                max_file_bytes: Some(2_000),
                safety_ratio: Some(0.5),
            },
        );
        let discord = resolve_audio_delivery_profile(Some("discord"), &config);
        assert_eq!(discord.max_file_bytes, 2_000);
        assert_eq!(discord.target_file_bytes(), 1_000);
    }

    struct CopyProcessor {
        fail: bool,
        concatenating: bool,
        overhead: usize,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl CopyProcessor {
        fn new(fail: bool, concatenating: bool) -> Self {
            Self {
                fail,
                concatenating,
                overhead: 0,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_overhead(mut self, overhead: usize) -> Self {
            self.overhead = overhead;
            self
        }
    }

    #[async_trait]
    impl AudioPostProcessor for CopyProcessor {
        async fn concat(&self, inputs: &[PathBuf], output: &Path, _voice_compatible: bool) -> bool {
            self.calls
                .lock()
                .unwrap()
                .push(format!("concat:{}", inputs.len()));
            if self.fail {
                return false;
            }
            let mut bytes = vec![b'H'; self.overhead];
            if self.concatenating {
                for path in inputs {
                    bytes.extend_from_slice(&std::fs::read(path).unwrap());
                }
            }
            std::fs::write(output, bytes).unwrap();
            true
        }

        async fn convert_to_opus(&self, input: &Path, output: &Path) -> bool {
            self.calls.lock().unwrap().push("opus".to_owned());
            if self.fail {
                return false;
            }
            let bytes = std::fs::read(input).unwrap();
            std::fs::write(output, [b"OggS".as_slice(), &bytes].concat()).unwrap();
            true
        }
    }

    #[tokio::test]
    async fn repair_ogg_container_transcodes_or_renames_honestly() {
        let temp = tempfile::tempdir().unwrap();
        let ogg = temp.path().join("real.ogg");
        std::fs::write(&ogg, b"OggSdata").unwrap();
        let processor = CopyProcessor::new(false, false);
        assert_eq!(repair_ogg_container(&ogg, &processor).await, ogg);
        assert!(processor.calls.lock().unwrap().is_empty());

        let mislabeled = temp.path().join("mislabeled.ogg");
        std::fs::write(&mislabeled, b"ID3mp3data").unwrap();
        assert_eq!(
            repair_ogg_container(&mislabeled, &processor).await,
            mislabeled
        );
        assert_eq!(std::fs::read(&mislabeled).unwrap(), b"OggSID3mp3data");
        assert_eq!(*processor.calls.lock().unwrap(), vec!["opus"]);

        let failed = temp.path().join("failed.ogg");
        std::fs::write(&failed, b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        let failing = CopyProcessor::new(true, false);
        let honest = repair_ogg_container(&failed, &failing).await;
        assert_eq!(honest, temp.path().join("failed.wav"));
        assert!(!failed.exists());
        assert!(honest.exists());
    }

    #[tokio::test]
    async fn finalize_voice_delivery_matches_provider_rules() {
        let temp = tempfile::tempdir().unwrap();
        let processor = CopyProcessor::new(false, false);
        let mp3 = temp.path().join("speech.mp3");
        std::fs::write(&mp3, b"ID3data").unwrap();
        let (path, compatible) = finalize_voice_delivery(
            mp3.clone(),
            "xai",
            VoiceDeliveryKind::Builtin,
            true,
            &processor,
        )
        .await;
        assert_eq!(path, temp.path().join("speech.ogg"));
        assert!(compatible);
        assert_eq!(*processor.calls.lock().unwrap(), vec!["opus"]);

        let mp3 = temp.path().join("native.mp3");
        std::fs::write(&mp3, b"ID3data").unwrap();
        let (path, compatible) =
            finalize_voice_delivery(mp3, "openai", VoiceDeliveryKind::Builtin, true, &processor)
                .await;
        assert_eq!(path, temp.path().join("native.mp3"));
        assert!(!compatible);

        let ogg = temp.path().join("native.ogg");
        std::fs::write(&ogg, b"OggSdata").unwrap();
        let (path, compatible) =
            finalize_voice_delivery(ogg, "openai", VoiceDeliveryKind::Builtin, true, &processor)
                .await;
        assert_eq!(path, temp.path().join("native.ogg"));
        assert!(compatible);

        let command_out = temp.path().join("cmd.mp3");
        std::fs::write(&command_out, b"ID3data").unwrap();
        let (path, compatible) = finalize_voice_delivery(
            command_out,
            "custom",
            VoiceDeliveryKind::Command {
                voice_compatible: false,
            },
            true,
            &processor,
        )
        .await;
        assert_eq!(path, temp.path().join("cmd.mp3"));
        assert!(!compatible);

        let opted_in = temp.path().join("opted.mp3");
        std::fs::write(&opted_in, b"ID3data").unwrap();
        let (path, compatible) = finalize_voice_delivery(
            opted_in,
            "custom",
            VoiceDeliveryKind::Command {
                voice_compatible: true,
            },
            false,
            &processor,
        )
        .await;
        assert_eq!(path, temp.path().join("opted.mp3"));
        assert!(compatible);
    }

    #[test]
    fn pack_groups_by_target_size_and_suffix() {
        let temp = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for index in 0..5 {
            let path = temp.path().join(format!("chunk{index:02}.mp3"));
            std::fs::write(&path, vec![b'x'; 300]).unwrap();
            files.push(path);
        }
        let profile = AudioDeliveryProfile {
            platform: "default".to_owned(),
            max_file_bytes: 1_000,
            safety_ratio: 0.5,
        };
        let groups = pack_audio_files_for_delivery(&files, &profile).unwrap();
        assert_eq!(groups.len(), 5);
        assert!(groups.iter().all(|group| group.len() == 1));
        let ogg = temp.path().join("o.ogg");
        std::fs::write(&ogg, vec![b'x'; 100]).unwrap();
        let small = AudioDeliveryProfile {
            platform: "default".to_owned(),
            max_file_bytes: 10_000,
            safety_ratio: 0.85,
        };
        let groups = pack_audio_files_for_delivery(&[files[0].clone(), ogg], &small).unwrap();
        assert_eq!(groups.len(), 2);
    }

    #[tokio::test]
    async fn build_delivery_files_combines_splits_and_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let mut chunks = Vec::new();
        for index in 0..2 {
            let path = temp.path().join(format!("chunk{index}.mp3"));
            std::fs::write(&path, b"DATA").unwrap();
            chunks.push(path);
        }
        let profile = AudioDeliveryProfile {
            platform: "default".to_owned(),
            max_file_bytes: 20,
            safety_ratio: 0.85,
        };
        let processor = CopyProcessor::new(false, true);
        let output = temp.path().join("out.mp3");
        let (paths, combined) =
            build_audio_delivery_files(&chunks, &output, &profile, false, &processor)
                .await
                .unwrap();
        assert_eq!(paths, vec![output.clone()]);
        assert!(combined);
        assert_eq!(std::fs::read(&output).unwrap(), b"DATADATA");

        // Concatenation producing a result larger than the hard cap splits back to parts.
        let mut chunks = Vec::new();
        for index in 0..2 {
            let path = temp.path().join(format!("big{index}.mp3"));
            std::fs::write(&path, b"1234").unwrap();
            chunks.push(path);
        }
        let split_processor = CopyProcessor::new(false, true).with_overhead(2);
        let split_output = temp.path().join("split.mp3");
        let profile = AudioDeliveryProfile {
            platform: "default".to_owned(),
            max_file_bytes: 9,
            safety_ratio: 0.9,
        };
        let (paths, combined) =
            build_audio_delivery_files(&chunks, &split_output, &profile, false, &split_processor)
                .await
                .unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].to_string_lossy().contains(".part01."));
        assert!(paths[1].to_string_lossy().contains(".part02."));
        assert!(!combined);
        assert!(!split_output.exists());

        let oversized = temp.path().join("oversized.mp3");
        std::fs::write(&oversized, b"1234567890").unwrap();
        let tiny = AudioDeliveryProfile {
            platform: "default".to_owned(),
            max_file_bytes: 4,
            safety_ratio: 0.85,
        };
        let error = build_audio_delivery_files(
            &[oversized],
            &temp.path().join("never.mp3"),
            &tiny,
            false,
            &processor,
        )
        .await
        .unwrap_err();
        assert!(error.contains("exceeds"), "{error}");
    }
}
