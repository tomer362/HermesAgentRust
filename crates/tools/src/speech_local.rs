//! Local TTS runtime command seam for NeuTTS / KittenTTS / Piper.
//!
//! Upstream `speech/synthesis/local.py` imports the Python packages (or shells out to the
//! NeuTTS helper). This Rust port keeps the same staged-output contract through an explicit
//! per-provider runtime command (`tts.neutts.command` / `tts.kittentts.command` /
//! `tts.piper.command`) executed through the injectable [`CommandRunner`], with deterministic
//! placeholders and no model-supplied output path ever reaching the command.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use hermes_config::media::{TtsConfig, TtsLocalConfig};

use crate::command_runner::{CommandError, CommandRunner, child_env};
use crate::speech_command::{DEFAULT_COMMAND_TTS_TIMEOUT_SECONDS, render_command_template};

pub const LOCAL_TTS_PLACEHOLDERS: &[&str] = &[
    "text",
    "text_path",
    "output_path",
    "voice",
    "model",
    "speed",
    "ref_audio",
    "ref_text",
];

pub fn local_section<'a>(config: &'a TtsConfig, provider: &str) -> Option<&'a TtsLocalConfig> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "neutts" => Some(&config.neutts),
        "kittentts" => Some(&config.kittentts),
        "piper" => Some(&config.piper),
        _ => None,
    }
}

pub fn missing_runtime_error(provider: &str) -> String {
    format!(
        "TTS provider '{provider}' is a local on-device engine whose Python runtime is not bundled in this Rust port. Configure an installed runtime executable in config.yaml under tts.{provider}.command using placeholders {{{}}}; for example: `piper --model {{model}} --output_file {{output_path}}`.",
        LOCAL_TTS_PLACEHOLDERS.join("}, {")
    )
}

/// Synthesize through a configured local runtime command, staging output in a temp directory
/// and moving it into place only after the command succeeds with non-empty audio.
#[allow(clippy::too_many_arguments)]
pub async fn synthesize_local_tts(
    runner: &dyn CommandRunner,
    profile: &Path,
    provider: &str,
    config: &TtsConfig,
    speed: f64,
    text: &str,
    target: &Path,
) -> Result<(), String> {
    let section = local_section(config, provider).ok_or_else(|| missing_runtime_error(provider))?;
    let template = section.command.trim();
    if template.is_empty() {
        return Err(missing_runtime_error(provider));
    }
    let temp = tempfile::tempdir().map_err(|error| format!("local TTS tempdir failed: {error}"))?;
    let text_path = temp.path().join("input.txt");
    std::fs::write(&text_path, text).map_err(|error| format!("write local TTS input: {error}"))?;
    // Local engines synthesize WAV natively; the upstream fallback renames when ffmpeg is absent.
    let staged = temp.path().join("output.wav");
    let mut placeholders: BTreeMap<&str, String> = BTreeMap::new();
    placeholders.insert("text", text.to_owned());
    placeholders.insert("text_path", text_path.to_string_lossy().into_owned());
    placeholders.insert("output_path", staged.to_string_lossy().into_owned());
    placeholders.insert("voice", section.voice.clone());
    placeholders.insert("model", section.model.clone());
    placeholders.insert("speed", format!("{}", section.speed.unwrap_or(speed)));
    placeholders.insert("ref_audio", section.ref_audio.clone());
    placeholders.insert("ref_text", section.ref_text.clone());
    let command = render_command_template(template, &placeholders, None)?;
    let timeout = Duration::from_secs_f64(
        section
            .timeout_secs
            .unwrap_or(DEFAULT_COMMAND_TTS_TIMEOUT_SECONDS),
    );
    let env = child_env(profile, &[]);
    match runner.run(&command, timeout, &env).await {
        Ok(_) => {}
        Err(CommandError::TimedOut { .. }) => {
            return Err(format!(
                "Local TTS runtime '{provider}' timed out after {}s",
                timeout.as_secs()
            ));
        }
        Err(other) => {
            return Err(format!(
                "Local TTS runtime '{provider}' {}",
                other.message()
            ));
        }
    }
    let bytes = std::fs::read(&staged).map_err(|error| {
        format!(
            "Local TTS runtime '{provider}' completed without writing output at the staged path: {error}"
        )
    })?;
    if bytes.is_empty() {
        return Err(format!(
            "Local TTS runtime '{provider}' produced empty audio"
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("create output dir: {error}"))?;
    }
    let temporary = target.with_file_name(format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tts"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temporary, &bytes)
        .map_err(|error| format!("write local TTS output: {error}"))?;
    std::fs::rename(&temporary, target).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("move local TTS output: {error}")
    })
}
