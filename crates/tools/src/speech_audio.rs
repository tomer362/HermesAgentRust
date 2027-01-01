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

use crate::command_runner::{CommandError, CommandRunner, child_env};
use crate::media;
use crate::speech_command::render_command_template;
use async_trait::async_trait;

pub const SILK_COMMAND_ENV: &str = "HERMES_SILK_CONVERT_COMMAND";
pub const SILK_UNSUPPORTED_ERROR: &str = "Unsupported format: .silk. Install the optional 'pilk' dependency to enable WeChat voice transcription.";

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

async fn run_tool(
    runner: &dyn CommandRunner,
    profile: &Path,
    command: &str,
    timeout: Duration,
    label: &str,
) -> Result<String, String> {
    let env = child_env(profile, &[]);
    match runner.run(command, timeout, &env).await {
        Ok(output) => Ok(output.stdout),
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

impl FfmpegSttAudioProcessor {
    fn ffmpeg(profile: &Path) -> String {
        find_binary(profile, "HERMES_FFMPEG_BINARY", "ffmpeg")
    }

    fn ffprobe(profile: &Path) -> String {
        find_binary(profile, "HERMES_FFPROBE_BINARY", "ffprobe")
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
        let pattern = output_dir.join("part%03d.m4a");
        let template = format!(
            "{} -y -loglevel error -i {{input_path}} -vn -c copy -f segment -segment_time {:.3} -reset_timestamps 1 {{pattern}}",
            Self::ffmpeg(profile),
            target
        );
        let command = render_command_template(
            &template,
            &placeholder_map(&[
                ("input_path", input.display().to_string()),
                ("pattern", pattern.display().to_string()),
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
        assert!(commands[2].contains("-segment_time 12.500"), "{commands:?}");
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
