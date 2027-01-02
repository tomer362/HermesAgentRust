//! Speech-to-text audio preprocessing and transcoding seams.
//!
//! Mirrors the bounded parts of upstream `speech/transcription/audio.py`,
//! `speech/transcription/chunking.py` and `speech/transcription/command.py`: the shared
//! 16 kHz mono m4a encode (`_transcode_audio_for_stt`), WeChat `.silk` decoding
//! (`_prepare_audio_for_transcription`), duration probing (`_probe_audio_duration`),
//! silence-agnostic segment splitting for oversized uploads (`_split`) and command-provider
//! `stt.providers.<name>.normalize: true`. All external binaries run through the existing
//! injectable [`CommandRunner`] seam; tests inject deterministic processors or fake runners.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::command_runner::{CommandError, CommandOutput, CommandRunner, child_env};
use crate::media;
use crate::speech_command::render_command_template;
use async_trait::async_trait;

pub const SILK_COMMAND_ENV: &str = "HERMES_SILK_CONVERT_COMMAND";
pub const SILK_UNSUPPORTED_ERROR: &str = "Unsupported format: .silk. Install the optional 'pilk' dependency to enable WeChat voice transcription.";
pub const CAF_CONVERSION_ERROR: &str = "CAF audio could not be converted to WAV.";
pub const LOCAL_NATIVE_AUDIO_FORMATS: [&str; 3] = [".wav", ".aiff", ".aif"];

/// Cloud pre-upload silence-trim defaults (`speech/transcription/audio.py`).
pub const CLOUD_TRIM_THRESHOLD_DB_DEFAULT: i64 = -40;
pub const CLOUD_TRIM_KEEP_MS_DEFAULT: u64 = 300;
pub const CLOUD_TRIM_MIN_SAVING: f64 = 0.10;
pub const CLOUD_TRIM_MIN_RESULT_SECONDS: f64 = 0.3;
pub const CLOUD_TRIM_MIN_INPUT_SECONDS: f64 = 12.0;
/// How far back from the ideal cut a silence midpoint may sit and still be used.
pub const MAX_SILENCE_LOOKBACK_SECONDS: f64 = 60.0;
const SILENCE_DETECT_FILTER: &str = "silencedetect=noise=-35dB:d=0.4";

/// Resolved `stt.cloud_trim_*` configuration for the best-effort cloud STT silence trim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudTrimSettings {
    pub enabled: bool,
    pub threshold_db: i64,
    pub keep_ms: u64,
}

impl Default for CloudTrimSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: CLOUD_TRIM_THRESHOLD_DB_DEFAULT,
            keep_ms: CLOUD_TRIM_KEEP_MS_DEFAULT,
        }
    }
}

impl CloudTrimSettings {
    pub fn from_config(config: &hermes_config::media::SttConfig) -> Self {
        Self {
            enabled: config.cloud_trim_silence,
            threshold_db: config.cloud_trim_threshold_db,
            keep_ms: config.cloud_trim_keep_ms,
        }
    }

    pub fn keep_seconds(self) -> f64 {
        self.keep_ms as f64 / 1000.0
    }

    /// All-silence guard floor scaled with `keep_ms`: output that is solely kept pause must never
    /// upload as "speech".
    pub fn min_result_seconds(self) -> f64 {
        CLOUD_TRIM_MIN_RESULT_SECONDS.max(2.0 * self.keep_seconds())
    }

    pub fn filter_expression(self) -> String {
        let threshold = self.threshold_db;
        let keep = self.keep_seconds();
        format!(
            "silenceremove=start_periods=1:start_threshold={threshold}dB:start_silence={keep:.3}:stop_periods=-1:stop_threshold={threshold}dB:stop_silence={keep:.3}"
        )
    }
}

/// Parse `silence_start: <sec>` / `silence_end: <sec>` pairs from ffmpeg's `silencedetect`
/// output into silence midpoints in seconds. Unparseable/unpaired lines are ignored.
pub fn parse_silence_midpoints(stderr: &str) -> Vec<f64> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut tokens = stderr.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "silence_start:" {
            if let Some(value) = tokens
                .next()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| value.is_finite())
            {
                starts.push(value);
            }
        } else if token == "silence_end:"
            && let Some(value) = tokens
                .next()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| value.is_finite())
        {
            ends.push(value);
        }
    }
    starts
        .into_iter()
        .zip(ends)
        .filter_map(|(start, end)| {
            let start = start.max(0.0);
            let midpoint = (start + end) / 2.0;
            (midpoint.is_finite() && end > 0.0).then_some(midpoint)
        })
        .collect()
}

/// Cut times giving segments no longer than *target*, each at the latest silence midpoint in the
/// lookback window before the ideal cut when one exists, else the ideal cut (`chunking.py::_cut_points`).
pub fn cut_points(duration: f64, target: f64, silences: &[f64]) -> Vec<f64> {
    if !duration.is_finite() || duration <= 0.0 || !target.is_finite() || target <= 0.0 {
        return Vec::new();
    }
    let target = target.max(1.0);
    let lookback = MAX_SILENCE_LOOKBACK_SECONDS.min(target / 4.0);
    let mut cuts = Vec::new();
    let mut position = 0.0;
    while duration - position > target {
        let ideal = position + target;
        let nearby = silences
            .iter()
            .copied()
            .filter(|silence| {
                *silence > position
                    && *silence >= ideal - lookback
                    && *silence <= ideal
                    && silence.is_finite()
            })
            .fold(None, |best: Option<f64>, candidate| {
                Some(best.map_or(candidate, |current| current.max(candidate)))
            });
        let cut = nearby.unwrap_or(ideal);
        // Guard against pathological silence values stalling the loop.
        let cut = if cut <= position { ideal } else { cut };
        cuts.push(cut);
        position = cut;
    }
    cuts
}

/// Injectable audio preprocessing seam used by `transcribe_audio` and command STT providers.
#[async_trait]
pub trait SttAudioProcessor: Send + Sync {
    /// Transcode `input` to the shared 16 kHz mono 32 kbps AAC/m4a STT upload profile.
    async fn transcode_to_m4a(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String>;

    /// Decode a WeChat `.silk` voice note into a WAV file. The default implementation shells
    /// out through `HERMES_SILK_CONVERT_COMMAND` (placeholders `{input_path}`/`{output_path}`)
    /// and otherwise returns the upstream pilk guidance error.
    async fn silk_to_wav(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String>;

    /// Probe the audio duration in seconds (ffprobe by default); `None` when unavailable.
    async fn probe_duration(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &Path,
        _input: &Path,
    ) -> Option<f64> {
        None
    }

    /// Split `input` into ordered parts no longer than about `target_seconds`.
    async fn split_audio(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
        target_seconds: f64,
    ) -> Result<Vec<PathBuf>, String>;

    /// Best-effort pre-upload silence trim for built-in cloud STT providers. Returns `None` to
    /// upload the original file (disabled, ffmpeg missing, error/timeout, ~empty result, or
    /// <10% saving). The default implementation leaves the audio untouched.
    async fn trim_silence_for_cloud(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &Path,
        _input: &Path,
        _work_dir: &Path,
        _settings: CloudTrimSettings,
    ) -> Option<PathBuf> {
        None
    }

    /// Convert an iMessage/CAF voice note to WAV before a remote provider upload. The default
    /// implementation refuses conversion; the production processor tries `ffmpeg` then `afconvert`.
    async fn caf_to_wav(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &Path,
        _input: &Path,
        _output_dir: &Path,
    ) -> Result<PathBuf, String> {
        Err(CAF_CONVERSION_ERROR.to_owned())
    }

    /// Normalize audio for local CLI STT when needed: WAV/AIFF inputs pass through unchanged,
    /// every other container is converted to WAV through `ffmpeg`. The default passes through.
    async fn prepare_local_audio(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &Path,
        input: &Path,
        _output_dir: &Path,
    ) -> Result<PathBuf, String> {
        Ok(input.to_path_buf())
    }
}

/// Production processor backed by `ffmpeg`/`ffprobe` (overridable with
/// `HERMES_FFMPEG_BINARY` / `HERMES_FFPROBE_BINARY`) and an optional silk conversion command.
#[derive(Clone, Copy, Debug, Default)]
pub struct FfmpegSttAudioProcessor;

fn find_binary(profile: &Path, env_name: &str, binary: &str) -> String {
    if let Some(configured) = media::profile_env(profile, env_name) {
        return configured;
    }
    let homebrew = format!("/opt/homebrew/bin/{binary}");
    if Path::new(&homebrew).is_file() {
        return homebrew;
    }
    let local = format!("/usr/local/bin/{binary}");
    if Path::new(&local).is_file() {
        return local;
    }
    binary.to_owned()
}

fn placeholder_map(
    pairs: &[(&'static str, String)],
) -> std::collections::BTreeMap<&'static str, String> {
    pairs.iter().cloned().collect()
}

async fn run_tool_output(
    runner: &dyn CommandRunner,
    profile: &Path,
    command: &str,
    timeout: Duration,
    label: &str,
) -> Result<CommandOutput, String> {
    let env = child_env(profile, &[]);
    match runner.run(command, timeout, &env).await {
        Ok(output) => Ok(output),
        Err(CommandError::TimedOut { .. }) => Err(format!("{label} timed out")),
        Err(error @ CommandError::Exit { .. }) => {
            let message = error.message();
            if message.contains("not found") || message.contains("code 127") {
                Err(format!("{label} was not found"))
            } else {
                Err(format!("{label} failed: {message}"))
            }
        }
        Err(error) => Err(format!("{label} failed: {}", error.message())),
    }
}

async fn run_tool(
    runner: &dyn CommandRunner,
    profile: &Path,
    command: &str,
    timeout: Duration,
    label: &str,
) -> Result<String, String> {
    run_tool_output(runner, profile, command, timeout, label)
        .await
        .map(|output| output.stdout)
}

impl FfmpegSttAudioProcessor {
    fn ffmpeg(profile: &Path) -> String {
        find_binary(profile, "HERMES_FFMPEG_BINARY", "ffmpeg")
    }

    fn afconvert(profile: &Path) -> String {
        if let Some(configured) = media::profile_env(profile, "HERMES_AFCONVERT_BINARY") {
            return configured;
        }
        "afconvert".to_owned()
    }

    fn ffprobe(profile: &Path) -> String {
        find_binary(profile, "HERMES_FFPROBE_BINARY", "ffprobe")
    }

    async fn silence_midpoints(
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
    ) -> Vec<f64> {
        let template = format!(
            "{} -hide_banner -nostats -i {{input_path}} -af {SILENCE_DETECT_FILTER} -f null -",
            Self::ffmpeg(profile)
        );
        let Ok(command) = render_command_template(
            &template,
            &placeholder_map(&[("input_path", input.display().to_string())]),
            None,
        ) else {
            return Vec::new();
        };
        let Ok(output) = run_tool_output(
            runner,
            profile,
            &command,
            Duration::from_secs(300),
            "ffmpeg silencedetect",
        )
        .await
        else {
            return Vec::new();
        };
        parse_silence_midpoints(&output.stderr)
    }
}

#[async_trait]
impl SttAudioProcessor for FfmpegSttAudioProcessor {
    async fn transcode_to_m4a(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("failed to create STT work directory: {error}"))?;
        let stem = input
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("audio");
        let output_path = output_dir.join(format!("{stem}-stt.m4a"));
        let template = format!(
            "{} -y -i {{input_path}} -vn -ac 1 -ar 16000 -c:a aac -b:a 32k -movflags +faststart {{output_path}}",
            Self::ffmpeg(profile)
        );
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("output_path", output_path.display().to_string()),
            ]),
            None,
        )?;
        run_tool(
            runner,
            profile,
            &command,
            Duration::from_secs(120),
            "ffmpeg STT transcode",
        )
        .await
        .map_err(|error| {
            if error.ends_with("was not found") {
                "audio needs transcoding for the STT API, but ffmpeg was not found".to_owned()
            } else {
                format!("failed to transcode audio for the STT API: {error}")
            }
        })?;
        let metadata = std::fs::metadata(&output_path).map_err(|_| {
            "failed to transcode audio for the STT API: ffmpeg produced no output file".to_owned()
        })?;
        if metadata.len() == 0 {
            return Err(
                "failed to transcode audio for the STT API: ffmpeg produced an empty file"
                    .to_owned(),
            );
        }
        Ok(output_path)
    }

    async fn silk_to_wav(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String> {
        let Some(template) = media::profile_env(profile, SILK_COMMAND_ENV) else {
            return Err(SILK_UNSUPPORTED_ERROR.to_owned());
        };
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("Failed to convert .silk audio for transcription: {error}"))?;
        let stem = input
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("audio");
        let output_path = output_dir.join(format!("{stem}.wav"));
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("output_path", output_path.display().to_string()),
                ("output_dir", output_dir.display().to_string()),
            ]),
            None,
        )
        .map_err(|error| format!("Failed to convert .silk audio for transcription: {error}"))?;
        run_tool(
            runner,
            profile,
            &command,
            Duration::from_secs(120),
            "silk conversion",
        )
        .await
        .map_err(|error| format!("Failed to convert .silk audio for transcription: {error}"))?;
        let metadata = std::fs::metadata(&output_path).map_err(|_| {
            "Failed to convert .silk audio for transcription: converter produced no WAV file"
                .to_owned()
        })?;
        if metadata.len() == 0 {
            return Err(
                "Failed to convert .silk audio for transcription: converter produced an empty WAV file"
                    .to_owned(),
            );
        }
        Ok(output_path)
    }

    async fn probe_duration(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
    ) -> Option<f64> {
        let template = format!(
            "{} -v error -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 {{input_path}}",
            Self::ffprobe(profile)
        );
        let command = render_command_template(
            &template,
            &placeholder_map(&[("input_path", input.display().to_string())]),
            None,
        )
        .ok()?;
        let stdout = run_tool(
            runner,
            profile,
            &command,
            Duration::from_secs(30),
            "ffprobe",
        )
        .await
        .ok()?;
        stdout
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value > 0.0)
    }

    async fn split_audio(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
        target_seconds: f64,
    ) -> Result<Vec<PathBuf>, String> {
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("failed to create STT segment directory: {error}"))?;
        let target = target_seconds.max(1.0);
        let silences = Self::silence_midpoints(runner, profile, input).await;
        let cuts = if silences.is_empty() {
            Vec::new()
        } else {
            let duration = self.probe_duration(runner, profile, input).await;
            duration
                .map(|duration| cut_points(duration, target, &silences))
                .unwrap_or_default()
        };
        let template = if cuts.is_empty() {
            format!(
                "{} -y -loglevel error -i {{input_path}} -vn -c copy -f segment -segment_time {:.3} -reset_timestamps 1 {{output_dir}}/part%03d.m4a",
                Self::ffmpeg(profile),
                target
            )
        } else {
            let times = cuts
                .iter()
                .map(|cut| format!("{cut:.3}"))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{} -y -loglevel error -i {{input_path}} -vn -c copy -f segment -segment_times {times} -reset_timestamps 1 {{output_dir}}/part%03d.m4a",
                Self::ffmpeg(profile)
            )
        };
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("output_dir", output_dir.display().to_string()),
            ]),
            None,
        )?;
        run_tool(
            runner,
            profile,
            &command,
            Duration::from_secs(300),
            "ffmpeg segment",
        )
        .await?;
        let mut parts: Vec<PathBuf> = std::fs::read_dir(output_dir)
            .map_err(|error| format!("failed to list STT segments: {error}"))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("part") && name.ends_with(".m4a"))
            })
            .collect();
        parts.sort();
        if parts.is_empty() {
            return Err("ffmpeg segment produced no parts".to_owned());
        }
        Ok(parts)
    }

    async fn trim_silence_for_cloud(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        work_dir: &Path,
        settings: CloudTrimSettings,
    ) -> Option<PathBuf> {
        if !settings.enabled {
            return None;
        }
        let original_duration = self.probe_duration(runner, profile, input).await?;
        if original_duration < CLOUD_TRIM_MIN_INPUT_SECONDS {
            return None;
        }
        std::fs::create_dir_all(work_dir).ok()?;
        let stem = input
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("audio");
        let trimmed_path = work_dir.join(format!("{stem}-trimmed.m4a"));
        let template = format!(
            "{} -y -i {{input_path}} -af {{audio_filter}} -vn -ac 1 -ar 16000 -c:a aac -b:a 32k -movflags +faststart {{output_path}}",
            Self::ffmpeg(profile)
        );
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("audio_filter", settings.filter_expression()),
                ("output_path", trimmed_path.display().to_string()),
            ]),
            None,
        )
        .ok()?;
        run_tool_output(
            runner,
            profile,
            &command,
            Duration::from_secs(120),
            "ffmpeg STT silence trim",
        )
        .await
        .ok()?;
        let trimmed_duration = self.probe_duration(runner, profile, &trimmed_path).await?;
        if trimmed_duration < settings.min_result_seconds() {
            return None;
        }
        if trimmed_duration > original_duration * (1.0 - CLOUD_TRIM_MIN_SAVING) {
            return None;
        }
        Some(trimmed_path)
    }

    async fn caf_to_wav(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("Failed to convert CAF audio for transcription: {error}"))?;
        let stem = input
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("audio");
        let output_path = output_dir.join(format!("{stem}.wav"));
        let candidates = [
            (
                format!(
                    "{} -y -i {{input_path}} {{output_path}}",
                    Self::ffmpeg(profile)
                ),
                "ffmpeg CAF to WAV",
            ),
            (
                format!(
                    "{} {{input_path}} {{output_path}} -d LEI16 -f WAVE",
                    Self::afconvert(profile)
                ),
                "afconvert CAF to WAV",
            ),
        ];
        let mut errors = Vec::new();
        for (template, label) in candidates {
            let _ = std::fs::remove_file(&output_path);
            let command = render_command_template(
                &template,
                &placeholder_map(&[
                    ("input_path", input.display().to_string()),
                    ("output_path", output_path.display().to_string()),
                ]),
                None,
            )?;
            match run_tool_output(runner, profile, &command, Duration::from_secs(300), label).await
            {
                Ok(_) => {
                    let metadata = std::fs::metadata(&output_path).map_err(|_| {
                        "Failed to convert CAF audio for transcription: converter produced no WAV file"
                            .to_owned()
                    })?;
                    if metadata.len() == 0 {
                        return Err(
                            "Failed to convert CAF audio for transcription: converter produced an empty WAV file"
                                .to_owned(),
                        );
                    }
                    return Ok(output_path);
                }
                Err(error) => errors.push(format!("{label}: {error}")),
            }
        }
        Err(format!(
            "Failed to convert CAF audio for transcription: {}",
            errors.join("; ")
        ))
    }

    async fn prepare_local_audio(
        &self,
        runner: &dyn CommandRunner,
        profile: &Path,
        input: &Path,
        output_dir: &Path,
    ) -> Result<PathBuf, String> {
        let extension = input
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| format!(".{}", value.to_ascii_lowercase()))
            .unwrap_or_default();
        if LOCAL_NATIVE_AUDIO_FORMATS.contains(&extension.as_str()) {
            return Ok(input.to_path_buf());
        }
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("Failed to convert audio for local STT: {error}"))?;
        let stem = input
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("audio");
        let output_path = output_dir.join(format!("{stem}.wav"));
        let template = format!(
            "{} -y -i {{input_path}} {{output_path}}",
            Self::ffmpeg(profile)
        );
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("output_path", output_path.display().to_string()),
            ]),
            None,
        )?;
        run_tool(
            runner,
            profile,
            &command,
            Duration::from_secs(300),
            "ffmpeg local STT conversion",
        )
        .await
        .map_err(|error| {
            if error.ends_with("was not found") {
                "Local STT fallback requires ffmpeg for non-WAV inputs, but ffmpeg was not found"
                    .to_owned()
            } else if error.ends_with("timed out") {
                "Audio conversion for local STT timed out".to_owned()
            } else {
                format!("Failed to convert audio for local STT: {error}")
            }
        })?;
        let metadata = std::fs::metadata(&output_path).map_err(|_| {
            "Failed to convert audio for local STT: ffmpeg produced no output file".to_owned()
        })?;
        if metadata.len() == 0 {
            return Err(
                "Failed to convert audio for local STT: ffmpeg produced an empty file".to_owned(),
            );
        }
        Ok(output_path)
    }
}

/// Per-provider single-request upload cap `(max_bytes, max_seconds)` mirroring upstream
/// `speech/transcription/chunking.py::upload_limit`.
pub fn upload_limit(provider: &str, model: Option<&str>) -> (u64, Option<f64>) {
    const MB: u64 = 1024 * 1024;
    let max_bytes = match provider {
        "openai" | "groq" | "deepinfra" => 25 * MB,
        "mistral" | "xai" => 500 * MB,
        "elevenlabs" => 5 * 1024 * MB - 1,
        _ => 25 * MB,
    };
    let max_seconds = match provider {
        "mistral" => Some(3600.0),
        "openai" => match model.unwrap_or("whisper-1") {
            "gpt-4o-transcribe" | "gpt-4o-mini-transcribe" => Some(450.0),
            "whisper-1" => Some(600.0),
            _ => None,
        },
        _ => None,
    };
    (max_bytes, max_seconds)
}

pub fn format_too_large(original_bytes: u64, max_bytes: u64, reason: &str) -> String {
    format!(
        "File too large: {:.1}MB (max {}MB) and it could not be split: {reason}",
        original_bytes as f64 / (1024.0 * 1024.0),
        max_bytes / (1024 * 1024)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use crate::command_runner::CommandOutput;

    type Handler = Arc<dyn Fn(&str) -> Result<CommandOutput, CommandError> + Send + Sync>;

    #[derive(Clone)]
    struct FakeRunner {
        commands: Arc<Mutex<Vec<String>>>,
        handler: Handler,
    }

    impl FakeRunner {
        fn new<F>(handler: F) -> Self
        where
            F: Fn(&str) -> Result<CommandOutput, CommandError> + Send + Sync + 'static,
        {
            Self {
                commands: Arc::new(Mutex::new(Vec::new())),
                handler: Arc::new(handler),
            }
        }
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn run(
            &self,
            command: &str,
            _timeout: Duration,
            _env: &HashMap<String, String>,
        ) -> Result<CommandOutput, CommandError> {
            self.commands.lock().unwrap().push(command.to_owned());
            (self.handler)(command)
        }
    }

    #[tokio::test]
    async fn ffmpeg_processor_runs_stt_encode_probe_and_segment_commands() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("note.ogg");
        std::fs::write(&input, b"ogg").unwrap();
        let out_dir = temp.path().join("work");
        let runner = FakeRunner::new(move |command| {
            if command.contains("silencedetect") {
                return Ok(CommandOutput::default());
            }
            if command.contains("format=duration") {
                return Ok(CommandOutput {
                    status_code: 0,
                    stdout: "42.5\n".to_owned(),
                    stderr: String::new(),
                });
            }
            if command.contains("-f segment") {
                let pattern = command
                    .split_whitespace()
                    .last()
                    .unwrap()
                    .trim_matches('\'')
                    .replace("%03d", "000");
                std::fs::write(pattern, b"part").unwrap();
                return Ok(CommandOutput::default());
            }
            let output = command
                .split_whitespace()
                .find(|token| token.ends_with("-stt.m4a"))
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"m4a-bytes").unwrap();
            Ok(CommandOutput::default())
        });
        let processor = FfmpegSttAudioProcessor;
        let converted = processor
            .transcode_to_m4a(&runner, temp.path(), &input, &out_dir)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&converted).unwrap(), b"m4a-bytes");
        assert_eq!(
            processor
                .probe_duration(&runner, temp.path(), &converted)
                .await,
            Some(42.5)
        );
        let parts = processor
            .split_audio(&runner, temp.path(), &converted, &out_dir, 12.5)
            .await
            .unwrap();
        assert_eq!(parts.len(), 1);
        let commands = runner.commands.lock().unwrap().clone();
        assert!(commands[0].contains("-ar 16000"), "{commands:?}");
        assert!(commands[0].contains("-c:a aac"), "{commands:?}");
        assert!(commands[3].contains("-segment_time 12.500"), "{commands:?}");
    }

    #[test]
    fn silence_midpoints_and_cut_points_follow_upstream_rules() {
        let stderr = "[silencedetect @ 0x1] silence_start: 9.5\n\
            [silencedetect @ 0x1] silence_end: 11.5 | silence_duration: 2\n\
            [silencedetect @ 0x1] silence_start: -1\n\
            [silencedetect @ 0x1] silence_end: 1\n";
        assert_eq!(parse_silence_midpoints(stderr), vec![10.5, 0.5]);
        assert!(parse_silence_midpoints("no silence markers").is_empty());

        assert_eq!(cut_points(30.0, 12.0, &[11.5, 23.0]), vec![11.5, 23.0]);
        assert_eq!(cut_points(10.0, 12.0, &[5.0]), Vec::<f64>::new());
        // No nearby silence: ideal cut. Far-away silence outside the lookback is ignored.
        assert_eq!(cut_points(30.0, 12.0, &[2.0]), vec![12.0, 24.0]);
        assert!(cut_points(f64::NAN, 12.0, &[5.0]).is_empty());
    }

    #[tokio::test]
    async fn ffmpeg_split_uses_silence_aware_cut_times_when_available() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("long.m4a");
        std::fs::write(&input, b"m4a").unwrap();
        let out_dir = temp.path().join("segments");
        let runner = FakeRunner::new(move |command| {
            if command.contains("silencedetect") {
                return Ok(CommandOutput {
                    status_code: 0,
                    stdout: String::new(),
                    stderr: "silence_start: 9.5\nsilence_end: 11.5\nsilence_start: 19\nsilence_end: 21\n"
                        .to_owned(),
                });
            }
            if command.contains("format=duration") {
                return Ok(CommandOutput {
                    status_code: 0,
                    stdout: "36.0\n".to_owned(),
                    stderr: String::new(),
                });
            }
            if command.contains("-f segment") {
                let pattern = command
                    .split_whitespace()
                    .last()
                    .unwrap()
                    .trim_matches('\'')
                    .to_owned();
                for index in 0..3 {
                    let path = pattern.replace("%03d", &format!("{index:03}"));
                    std::fs::write(path, b"part").unwrap();
                }
                return Ok(CommandOutput::default());
            }
            Ok(CommandOutput::default())
        });
        let processor = FfmpegSttAudioProcessor;
        let parts = processor
            .split_audio(&runner, temp.path(), &input, &out_dir, 12.0)
            .await
            .unwrap();
        assert_eq!(parts.len(), 3);
        let commands = runner.commands.lock().unwrap().clone();
        assert!(
            commands
                .iter()
                .any(|command| command.contains("silencedetect=noise=-35dB:d=0.4")),
            "{commands:?}"
        );
        let segment = commands
            .iter()
            .find(|command| command.contains("-f segment"))
            .unwrap();
        assert!(
            segment.contains("-segment_times 10.500,20.000,32.000"),
            "{segment}"
        );
        assert!(!segment.contains("-segment_time "), "{segment}");
    }

    #[tokio::test]
    async fn cloud_silence_trim_gates_by_duration_saving_and_all_silence_guard() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("meeting.ogg");
        std::fs::write(&input, b"ogg").unwrap();
        let work = temp.path().join("trim");
        let make_runner = |trimmed_duration: &'static str| {
            FakeRunner::new(move |command| {
                if command.contains("format=duration") {
                    let duration = if command.contains("-trimmed.m4a") {
                        trimmed_duration
                    } else {
                        "30.0"
                    };
                    return Ok(CommandOutput {
                        status_code: 0,
                        stdout: format!("{duration}\n"),
                        stderr: String::new(),
                    });
                }
                if command.contains("silenceremove") {
                    let output = command
                        .split_whitespace()
                        .last()
                        .unwrap()
                        .trim_matches('\'')
                        .to_owned();
                    std::fs::write(output, b"trimmed-m4a").unwrap();
                    return Ok(CommandOutput::default());
                }
                Ok(CommandOutput::default())
            })
        };
        let processor = FfmpegSttAudioProcessor;
        let settings = CloudTrimSettings::default();

        // 30s -> 18s saves 40%: trimmed copy returned with the shared encode profile + filter.
        let runner = make_runner("18.0");
        let trimmed = processor
            .trim_silence_for_cloud(&runner, temp.path(), &input, &work, settings)
            .await
            .expect("trim accepted");
        assert_eq!(std::fs::read(&trimmed).unwrap(), b"trimmed-m4a");
        let commands = runner.commands.lock().unwrap().clone();
        let trim_command = commands
            .iter()
            .find(|command| command.contains("silenceremove"))
            .unwrap();
        assert!(
            trim_command.contains(
                "silenceremove=start_periods=1:start_threshold=-40dB:start_silence=0.300:stop_periods=-1:stop_threshold=-40dB:stop_silence=0.300"
            ),
            "{trim_command}"
        );
        assert!(trim_command.contains("-ar 16000"), "{trim_command}");
        assert!(trim_command.contains("-c:a aac"), "{trim_command}");
        assert!(trim_command.contains("-b:a 32k"), "{trim_command}");

        // <10% saving discards the trimmed file.
        let runner = make_runner("28.0");
        assert!(
            processor
                .trim_silence_for_cloud(&runner, temp.path(), &input, &work, settings)
                .await
                .is_none()
        );
        // All-silence guard: under max(0.3s, 2 * keep_ms) is discarded.
        let runner = make_runner("0.2");
        assert!(
            processor
                .trim_silence_for_cloud(&runner, temp.path(), &input, &work, settings)
                .await
                .is_none()
        );
        // Disabled never probes or invokes ffmpeg.
        let runner = make_runner("18.0");
        let disabled = CloudTrimSettings {
            enabled: false,
            ..settings
        };
        assert!(
            processor
                .trim_silence_for_cloud(&runner, temp.path(), &input, &work, disabled)
                .await
                .is_none()
        );
        assert!(runner.commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn silk_default_is_upstream_error_and_env_command_converts() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("voice.silk");
        std::fs::write(&input, b"silk").unwrap();
        let runner = FakeRunner::new(move |command| {
            assert!(command.contains("fake-silk"), "{command}");
            let output = command
                .split_whitespace()
                .find(|token| token.ends_with(".wav"))
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"RIFF").unwrap();
            Ok(CommandOutput::default())
        });
        let processor = FfmpegSttAudioProcessor;
        let error = processor
            .silk_to_wav(&runner, temp.path(), &input, temp.path())
            .await
            .unwrap_err();
        assert!(error.contains("pilk"), "{error}");

        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join(".env"),
            format!("{SILK_COMMAND_ENV}=fake-silk {{input_path}} {{output_path}}\n"),
        )
        .unwrap();
        let converted = processor
            .silk_to_wav(&runner, &profile, &input, temp.path())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&converted).unwrap(), b"RIFF");
    }

    #[tokio::test]
    async fn caf_to_wav_tries_ffmpeg_then_afconvert_and_reports_errors() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("voice.caf");
        std::fs::write(&input, b"caff").unwrap();
        let out_dir = temp.path().join("work");

        // ffmpeg succeeds without touching afconvert.
        let runner = FakeRunner::new(|command| {
            assert!(command.starts_with("ffmpeg"), "{command}");
            let output = command
                .split_whitespace()
                .last()
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"RIFF-wav").unwrap();
            Ok(CommandOutput::default())
        });
        let processor = FfmpegSttAudioProcessor;
        let converted = processor
            .caf_to_wav(&runner, temp.path(), &input, &out_dir)
            .await
            .unwrap();
        assert_eq!(converted.file_name().unwrap(), "voice.wav");
        assert_eq!(std::fs::read(&converted).unwrap(), b"RIFF-wav");
        assert_eq!(runner.commands.lock().unwrap().len(), 1);

        // ffmpeg fails -> afconvert fallback writes the WAV.
        let runner = FakeRunner::new(|command| {
            if command.starts_with("ffmpeg") {
                return Err(CommandError::Exit {
                    code: 1,
                    stdout: String::new(),
                    stderr: "decoder error".to_owned(),
                });
            }
            assert!(command.starts_with("afconvert"), "{command}");
            assert!(command.contains("-d LEI16"), "{command}");
            let output = command
                .split_whitespace()
                .nth(2)
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"RIFF-afconvert").unwrap();
            Ok(CommandOutput::default())
        });
        let converted = processor
            .caf_to_wav(&runner, temp.path(), &input, &out_dir)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&converted).unwrap(), b"RIFF-afconvert");
        assert_eq!(runner.commands.lock().unwrap().len(), 2);

        // Both fail -> detailed error (callers map to the upstream CAF guidance copy).
        let runner = FakeRunner::new(|command| {
            Err(CommandError::Exit {
                code: 1,
                stdout: String::new(),
                stderr: format!("{command} failed"),
            })
        });
        let error = processor
            .caf_to_wav(&runner, temp.path(), &input, &out_dir)
            .await
            .unwrap_err();
        assert!(error.contains("ffmpeg CAF to WAV"), "{error}");
        assert!(error.contains("afconvert CAF to WAV"), "{error}");
    }

    #[tokio::test]
    async fn prepare_local_audio_passes_native_and_converts_other_containers() {
        let temp = tempfile::tempdir().unwrap();
        let out_dir = temp.path().join("local");
        let processor = FfmpegSttAudioProcessor;
        let runner = FakeRunner::new(|command| {
            assert!(command.starts_with("ffmpeg"), "{command}");
            let output = command
                .split_whitespace()
                .last()
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"RIFF-wav").unwrap();
            Ok(CommandOutput::default())
        });

        for native in ["clip.wav", "clip.aiff", "clip.AIF"] {
            let input = temp.path().join(native);
            std::fs::write(&input, b"native").unwrap();
            let prepared = processor
                .prepare_local_audio(&runner, temp.path(), &input, &out_dir)
                .await
                .unwrap();
            assert_eq!(prepared, input);
        }
        assert!(runner.commands.lock().unwrap().is_empty());

        let input = temp.path().join("clip.webm");
        std::fs::write(&input, b"webm").unwrap();
        let prepared = processor
            .prepare_local_audio(&runner, temp.path(), &input, &out_dir)
            .await
            .unwrap();
        assert_eq!(prepared.file_name().unwrap(), "clip.wav");
        assert_eq!(std::fs::read(&prepared).unwrap(), b"RIFF-wav");

        // Missing ffmpeg surfaces the upstream local STT copy.
        let missing = FakeRunner::new(|_| {
            Err(CommandError::Exit {
                code: 127,
                stdout: String::new(),
                stderr: "ffmpeg: not found".to_owned(),
            })
        });
        let error = processor
            .prepare_local_audio(&missing, temp.path(), &input, &out_dir)
            .await
            .unwrap_err();
        assert!(
            error.contains("Local STT fallback requires ffmpeg for non-WAV inputs"),
            "{error}"
        );
    }

    #[test]
    fn upload_limits_follow_upstream_provider_caps() {
        assert_eq!(
            upload_limit("openai", Some("whisper-1")).0,
            25 * 1024 * 1024
        );
        assert_eq!(
            upload_limit("openai", Some("gpt-4o-transcribe")).1,
            Some(450.0)
        );
        assert_eq!(upload_limit("openai", Some("whisper-1")).1, Some(600.0));
        assert_eq!(
            upload_limit("mistral", None),
            (500 * 1024 * 1024, Some(3600.0))
        );
        assert_eq!(upload_limit("xai", None).0, 500 * 1024 * 1024);
        assert_eq!(
            upload_limit("elevenlabs", None).0,
            5 * 1024 * 1024 * 1024 - 1
        );
        assert!(
            format_too_large(26 * 1024 * 1024, 25 * 1024 * 1024, "ffmpeg was not found")
                .contains("File too large")
        );
    }
}
