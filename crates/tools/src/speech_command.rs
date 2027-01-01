//! Quote-aware command templates and user-configured command TTS/STT providers.
//!
//! Mirrors the bounded parts of upstream `speech/command_provider.py`,
//! `speech/transcription/command.py` and the `local_command` fallback in
//! `speech/transcription/local.py`: `{placeholders}` are shell-quoted for their surrounding quote
//! context, `{{`/`}}` and POSIX backslash-escaped `\{placeholders}` stay literal, Windows
//! (`cmd /c`) refuses values holding cmd.exe metacharacters, and the caller's model-supplied
//! output path never reaches the command (staged output is moved into place afterwards).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use hermes_config::media::{CommandProviderConfig, SttConfig};

use crate::command_runner::{CommandError, CommandRunner, child_env};
use crate::media;
use crate::speech_audio::SttAudioProcessor;

pub const DEFAULT_COMMAND_TTS_TIMEOUT_SECONDS: f64 = 120.0;
pub const DEFAULT_COMMAND_TTS_OUTPUT_FORMAT: &str = "mp3";
pub const COMMAND_TTS_OUTPUT_FORMATS: [&str; 8] =
    ["mp3", "wav", "ogg", "flac", "m4a", "aac", "amr", "opus"];
pub const DEFAULT_COMMAND_TTS_MAX_TEXT_LENGTH: usize = 5000;
pub const DEFAULT_COMMAND_STT_TIMEOUT_SECONDS: f64 = 300.0;
pub const DEFAULT_COMMAND_STT_LANGUAGE: &str = "en";
pub const DEFAULT_COMMAND_STT_OUTPUT_FORMAT: &str = "txt";
pub const COMMAND_STT_OUTPUT_FORMATS: [&str; 4] = ["txt", "json", "srt", "vtt"];
pub const LOCAL_STT_COMMAND_ENV: &str = "HERMES_LOCAL_STT_COMMAND";

const WINDOWS_CMD_UNSAFE: &str = "&|^<>%!\"\r\n";

fn platform_os_name(os_name: Option<&str>) -> &str {
    match os_name {
        Some(value) => value,
        None if cfg!(windows) => "nt",
        None => "posix",
    }
}

/// Shell quote char (`'` / `"`) active right before `position`, or `None`.
pub fn shell_quote_context(command_template: &str, position: usize) -> Option<char> {
    let bytes = command_template.as_bytes();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < position.min(bytes.len()) {
        let ch = bytes[index] as char;
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = None;
                }
            }
            _ => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch == '\\' {
                    index += 1;
                }
            }
        }
        index += 1;
    }
    quote
}

fn windows_list2cmdline(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_owned();
    }
    if !value.contains([' ', '\t', '"']) {
        return value.to_owned();
    }
    let mut result = String::from("\"");
    let mut backslashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            result.push_str(&"\\".repeat(backslashes * 2 + 1));
            result.push('"');
            backslashes = 0;
        } else {
            if backslashes > 0 {
                result.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
            }
            result.push(ch);
        }
    }
    if backslashes > 0 {
        result.push_str(&"\\".repeat(backslashes * 2));
    }
    result.push('"');
    result
}

fn posix_shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let safe = value.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
            )
    });
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Quote a placeholder value for its shell context (upstream `quote_command_placeholder`).
pub fn quote_command_placeholder(
    value: &str,
    quote_context: Option<char>,
    os_name: Option<&str>,
) -> Result<String, String> {
    let windows = platform_os_name(os_name) == "nt";
    if windows {
        let unsafe_chars: String = WINDOWS_CMD_UNSAFE
            .chars()
            .filter(|ch| value.contains(*ch))
            .collect();
        if !unsafe_chars.is_empty() {
            return Err(format!(
                "command provider placeholder value contains characters cmd.exe cannot quote safely: {unsafe_chars:?}"
            ));
        }
    }
    Ok(match quote_context {
        Some('\'') => value.replace('\'', "'\\''"),
        Some('"') => {
            if windows {
                let trailing = value.chars().rev().take_while(|ch| *ch == '\\').count();
                format!("{value}{}", "\\".repeat(trailing))
            } else {
                value
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('$', "\\$")
                    .replace('`', "\\`")
            }
        }
        _ => {
            if windows {
                windows_list2cmdline(value)
            } else {
                posix_shell_quote(value)
            }
        }
    })
}

/// Replace `{name}` placeholders quote-aware while preserving `{{`/`}}`.
pub fn render_command_template(
    command_template: &str,
    placeholders: &BTreeMap<&str, String>,
    os_name: Option<&str>,
) -> Result<String, String> {
    let windows = platform_os_name(os_name) == "nt";
    let bytes = command_template.as_bytes();
    let mut rendered = String::with_capacity(command_template.len() + 32);
    let mut replacements: Vec<String> = Vec::new();
    let mut index = 0usize;
    let preceding = |position: usize| -> Option<u8> {
        if position == 0 {
            None
        } else {
            Some(bytes[position - 1])
        }
    };
    while index < bytes.len() {
        let ch = bytes[index] as char;
        if ch == '{' {
            let (double, prefix_len) = if index + 1 < bytes.len() && bytes[index + 1] == b'{' {
                (true, 2usize)
            } else {
                (false, 1usize)
            };
            let start = index + prefix_len;
            let closing = if double { "}}" } else { "}" };
            if let Some(relative_end) = command_template[start..].find(closing) {
                let end = start + relative_end;
                let name = &command_template[start..end];
                let preceded_dollar = preceding(index) == Some(b'$');
                let preceded_backslash = preceding(index) == Some(b'\\');
                let blocked = preceded_dollar || (!windows && preceded_backslash);
                if let Some(value) = placeholders.get(name)
                    && !blocked
                {
                    let quote = shell_quote_context(command_template, index);
                    let quoted = quote_command_placeholder(value, quote, os_name)?;
                    let token = format!("\u{E000}{}\u{E001}", replacements.len());
                    replacements.push(quoted);
                    rendered.push_str(&token);
                    index = end + closing.len();
                    continue;
                }
            }
            rendered.push(ch);
            index += 1;
            continue;
        }
        let next = command_template[index..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        rendered.push_str(&command_template[index..index + next]);
        index += next;
    }
    rendered = rendered.replace("{{", "{").replace("}}", "}");
    for (position, value) in replacements.iter().enumerate() {
        let token = format!("\u{E000}{position}\u{E001}");
        rendered = rendered.replace(&token, value);
    }
    Ok(rendered)
}

pub fn command_tts_output_format(
    config: &CommandProviderConfig,
    output_path: Option<&Path>,
) -> String {
    if let Some(extension) = output_path
        .and_then(|path| path.extension())
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        && COMMAND_TTS_OUTPUT_FORMATS.contains(&extension.as_str())
    {
        return extension;
    }
    config.output_format(
        &COMMAND_TTS_OUTPUT_FORMATS,
        DEFAULT_COMMAND_TTS_OUTPUT_FORMAT,
    )
}

pub fn command_stt_output_format(config: &CommandProviderConfig) -> String {
    config.output_format(
        &COMMAND_STT_OUTPUT_FORMATS,
        DEFAULT_COMMAND_STT_OUTPUT_FORMAT,
    )
}

fn replace_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("output"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    if cfg!(windows) {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        error.to_string()
    })
}

/// Run a user-configured `tts.providers.<name>` command, staging output in a temp directory and
/// moving it into place only after the command succeeds and produced output.
pub async fn synthesize_command_tts(
    runner: &dyn CommandRunner,
    profile: &Path,
    provider_name: &str,
    config: &CommandProviderConfig,
    tts_speed: f64,
    text: &str,
    output_path: &Path,
) -> Result<(), String> {
    let template = config.command.trim();
    if template.is_empty() {
        return Err(format!(
            "tts.providers.{provider_name}.command is not configured"
        ));
    }
    let output_format = command_tts_output_format(config, Some(output_path));
    let timeout_seconds = config.timeout_seconds(DEFAULT_COMMAND_TTS_TIMEOUT_SECONDS);
    let temp = tempfile::tempdir().map_err(|error| format!("command tempdir failed: {error}"))?;
    let text_path = temp.path().join("input.txt");
    std::fs::write(&text_path, text).map_err(|error| format!("write command input: {error}"))?;
    let staged = temp.path().join(format!("output.{output_format}"));
    let mut placeholders: BTreeMap<&str, String> = BTreeMap::new();
    placeholders.insert("input_path", text_path.display().to_string());
    placeholders.insert("text_path", text_path.display().to_string());
    placeholders.insert("output_path", staged.display().to_string());
    placeholders.insert("format", output_format.clone());
    placeholders.insert("voice", config.voice.clone().unwrap_or_default());
    placeholders.insert("model", config.model.clone().unwrap_or_default());
    placeholders.insert("speed", config.speed.unwrap_or(tts_speed).to_string());
    let command = render_command_template(template, &placeholders, None)?;
    let env = child_env(profile, &config.env_passthrough);
    runner
        .run(&command, Duration::from_secs_f64(timeout_seconds), &env)
        .await
        .map_err(|error| match error {
            CommandError::TimedOut { .. } => {
                format!("TTS provider '{provider_name}' timed out after {timeout_seconds}s")
            }
            other => format!("TTS provider '{provider_name}' {}", other.message()),
        })?;
    if !staged.is_file() {
        return Err(format!(
            "TTS provider '{provider_name}' produced no output at {}",
            output_path.display()
        ));
    }
    let bytes =
        std::fs::read(&staged).map_err(|error| format!("read command TTS output: {error}"))?;
    if bytes.is_empty() {
        return Err(format!(
            "TTS provider '{provider_name}' produced no output at {}",
            output_path.display()
        ));
    }
    replace_file_atomically(output_path, &bytes)?;
    Ok(())
}

/// Run a user-configured `stt.providers.<name>` command and read the transcript from its
/// output file (preferred) or stdout.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_command_stt(
    runner: &dyn CommandRunner,
    audio_processor: &dyn SttAudioProcessor,
    profile: &Path,
    provider_name: &str,
    config: &CommandProviderConfig,
    stt_config: &SttConfig,
    input_path: &Path,
    model_override: Option<&str>,
    language_override: Option<&str>,
) -> Result<String, String> {
    let template = config.command.trim();
    if template.is_empty() {
        return Err(format!(
            "stt.providers.{provider_name}.command is not configured"
        ));
    }
    let output_format = command_stt_output_format(config);
    let timeout_seconds = config.timeout_seconds(DEFAULT_COMMAND_STT_TIMEOUT_SECONDS);
    let language = language_override
        .map(str::to_owned)
        .or_else(|| config.language.clone())
        .or_else(|| {
            let configured = stt_config.language.trim();
            (!configured.is_empty()).then(|| configured.to_owned())
        })
        .unwrap_or_else(|| DEFAULT_COMMAND_STT_LANGUAGE.to_owned());
    let model = model_override
        .map(str::to_owned)
        .or_else(|| config.model.clone())
        .unwrap_or_default();
    let temp = tempfile::tempdir().map_err(|error| format!("command tempdir failed: {error}"))?;
    let normalized_input;
    let input_path = if config.normalize {
        match audio_processor
            .transcode_to_m4a(runner, profile, input_path, temp.path())
            .await
        {
            Ok(converted) => {
                normalized_input = converted;
                normalized_input.as_path()
            }
            Err(error) => {
                return Err(format!(
                    "stt.providers.{provider_name}.normalize: true but the audio could not be normalized for the command provider: {error}"
                ));
            }
        }
    } else {
        input_path
    };
    let output_path = temp.path().join(format!("transcript.{output_format}"));
    let mut placeholders: BTreeMap<&str, String> = BTreeMap::new();
    placeholders.insert("input_path", input_path.display().to_string());
    placeholders.insert("output_path", output_path.display().to_string());
    placeholders.insert("output_dir", temp.path().display().to_string());
    placeholders.insert("format", output_format.clone());
    placeholders.insert("language", language);
    placeholders.insert("model", model);
    let command = render_command_template(template, &placeholders, None)?;
    let env = child_env(profile, &config.env_passthrough);
    let output = runner
        .run(&command, Duration::from_secs_f64(timeout_seconds), &env)
        .await
        .map_err(|error| match error {
            CommandError::TimedOut { .. } => {
                format!("STT command provider '{provider_name}' timed out after {timeout_seconds}s")
            }
            other => format!("STT command provider '{provider_name}' {}", other.message()),
        })?;
    let file_text = if output_path.exists() {
        std::fs::read_to_string(&output_path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    } else {
        String::new()
    };
    if !file_text.is_empty() {
        return Ok(strip_bom(&file_text));
    }
    let stdout = output.stdout.trim();
    if !stdout.is_empty() {
        return Ok(strip_bom(stdout));
    }
    Err(format!(
        "Command STT provider wrote no output file at {} and produced no stdout",
        output_path.display()
    ))
}

fn strip_bom(text: &str) -> String {
    text.trim_start_matches('\u{feff}').trim().to_owned()
}

/// Normalize a Whisper language hint like upstream `_normalize_local_stt_language`.
pub fn normalize_local_stt_language(language: Option<&str>) -> String {
    let Some(raw) = language.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_COMMAND_STT_LANGUAGE.to_owned();
    };
    if matches!(raw, "繁體中文" | "繁体中文" | "简体中文" | "簡體中文") {
        return "zh".to_owned();
    }
    let folded = raw.to_ascii_lowercase().replace('_', "-");
    let candidate = folded.split('-').next().unwrap_or("");
    let valid_shape = candidate.len() == 2 || matches!(candidate, "haw" | "yue");
    if candidate.chars().all(|ch| ch.is_ascii_alphabetic()) && valid_shape {
        candidate.to_owned()
    } else {
        DEFAULT_COMMAND_STT_LANGUAGE.to_owned()
    }
}

/// Cloud-only model names fall back to the local default model (`base`).
pub fn normalize_local_stt_model(model: Option<&str>) -> String {
    let Some(raw) = model.map(str::trim).filter(|value| !value.is_empty()) else {
        return "base".to_owned();
    };
    if matches!(
        raw,
        "whisper-1"
            | "gpt-4o-mini-transcribe"
            | "gpt-4o-transcribe"
            | "gpt-transcribe"
            | "whisper-large-v3-turbo"
            | "whisper-large-v3"
            | "distil-whisper-large-v3-en"
    ) {
        "base".to_owned()
    } else {
        raw.to_owned()
    }
}

/// Run the `HERMES_LOCAL_STT_COMMAND` template (`local_command` / `local` fallback) and read the
/// first `.txt` transcript produced in its temp output directory.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_local_command(
    runner: &dyn CommandRunner,
    profile: &Path,
    template: &str,
    input_path: &Path,
    output_dir: &Path,
    language: &str,
    model: &str,
    env_passthrough: &[String],
) -> Result<String, String> {
    let mut placeholders: BTreeMap<&str, String> = BTreeMap::new();
    placeholders.insert("input_path", input_path.display().to_string());
    placeholders.insert("output_dir", output_dir.display().to_string());
    placeholders.insert("language", language.to_owned());
    placeholders.insert("model", model.to_owned());
    let command = render_command_template(template, &placeholders, None)?;
    let env = child_env(profile, env_passthrough);
    runner
        .run(&command, Duration::from_secs(300), &env)
        .await
        .map_err(|error| match error {
            CommandError::TimedOut { .. } => "Local STT command timed out after 300s".to_owned(),
            other => format!("Local STT failed: {}", other.message()),
        })?;
    let mut transcripts: Vec<_> = std::fs::read_dir(output_dir)
        .map_err(|error| format!("read local STT output dir: {error}"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("txt"))
        .collect();
    transcripts.sort();
    let Some(path) = transcripts.first() else {
        return Err("Local STT command completed but did not produce a .txt transcript".to_owned());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read local STT transcript: {error}"))?;
    Ok(strip_bom(&text))
}

/// Resolve the local command template from profile env (`HERMES_LOCAL_STT_COMMAND`), falling
/// back to the configured local runtime command (`stt.local.command`).
pub fn local_stt_command_template(profile: &Path) -> Option<String> {
    media::profile_env(profile, LOCAL_STT_COMMAND_ENV).or_else(|| {
        let config = media::media_config(profile).stt;
        let command = config.local.command.trim().to_owned();
        (!command.is_empty()).then_some(command)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placeholders(pairs: &[(&'static str, &str)]) -> BTreeMap<&'static str, String> {
        pairs
            .iter()
            .map(|(key, value)| (*key, (*value).to_owned()))
            .collect()
    }

    #[test]
    fn quote_context_detects_single_double_escaped_and_bare() {
        assert_eq!(shell_quote_context("tts {output_path}", 4), None);
        assert_eq!(shell_quote_context("tts \"{output_path}\"", 5), Some('"'));
        assert_eq!(shell_quote_context("tts '{output_path}'", 5), Some('\''));
        assert_eq!(
            shell_quote_context(r#"tts "foo \" {output_path}""#, 12),
            Some('"')
        );
    }

    #[test]
    fn template_substitution_preserves_braces_and_neutralizes_injection() {
        let values = placeholders(&[
            ("input_path", "/tmp/in.txt"),
            ("output_path", "/tmp/out; rm -rf /"),
            ("voice", "$(whoami)"),
            ("format", "mp3"),
            ("speed", "1.0"),
            ("model", ""),
        ]);
        let rendered = render_command_template(
            "tts --voice {voice} --in {input_path} --out {output_path}",
            &values,
            Some("posix"),
        )
        .unwrap();
        assert!(rendered.contains("'$(whoami)'"), "{rendered}");
        assert!(rendered.contains("'/tmp/out; rm -rf /'"), "{rendered}");

        let literal = render_command_template(
            "echo '{{not a placeholder}}' && tts --in {input_path}",
            &values,
            Some("posix"),
        )
        .unwrap();
        assert!(literal.contains("{not a placeholder}"), "{literal}");

        let double = render_command_template(
            "tts --voice \"{voice}\"",
            &placeholders(&[("voice", "bob's voice")]),
            Some("posix"),
        )
        .unwrap();
        assert_eq!(double, "tts --voice \"bob's voice\"");

        let unknown = render_command_template(
            "echo {unknown_name}",
            &placeholders(&[("input_path", "x")]),
            Some("posix"),
        )
        .unwrap();
        assert_eq!(unknown, "echo {unknown_name}");

        let json = render_command_template(
            r#"echo {{"foo": {input_path}}}"#,
            &placeholders(&[("input_path", "audio.wav")]),
            Some("posix"),
        )
        .unwrap();
        assert!(json.starts_with(r#"echo {"foo": "#), "{json}");
        assert!(json.ends_with('}'), "{json}");
        assert!(json.contains("audio.wav"), "{json}");
    }

    #[test]
    fn backslash_prefixed_placeholder_stays_literal_on_posix() {
        let values = placeholders(&[("input_path", "$(echo PWNED)")]);
        for template in [r#"echo "\{input_path}""#, r"echo \{input_path}"] {
            let rendered = render_command_template(template, &values, Some("posix")).unwrap();
            assert!(rendered.contains(r"\{input_path}"), "{rendered}");
            assert!(!rendered.contains("PWNED"), "{rendered}");
        }
        let rendered = render_command_template(
            r"piper -m C:\voices\{voice}.onnx",
            &placeholders(&[("voice", "amy")]),
            Some("nt"),
        )
        .unwrap();
        assert!(rendered.contains(r"C:\voices\amy.onnx"), "{rendered}");
    }

    #[test]
    fn windows_refuses_cmd_metacharacters_and_quotes_paths() {
        for bad in [
            r"C:\tmp\a&b.mp3",
            r"C:\tmp\a|b.mp3",
            r"C:\tmp\a^b.mp3",
            r"C:\tmp\a>b.mp3",
            r"C:\tmp\%TEMP%.mp3",
            r"C:\tmp\a!b.mp3",
            r#"C:\tmp\a"b.mp3"#,
            "a\nb",
        ] {
            let error = render_command_template(
                "tts --out {output_path}",
                &placeholders(&[("output_path", bad)]),
                Some("nt"),
            )
            .unwrap_err();
            assert!(error.contains("cmd.exe"), "{bad}: {error}");
        }
        let rendered = render_command_template(
            "tts --out {output_path}",
            &placeholders(&[("output_path", r"C:\Users\Me\My Audio\out.mp3")]),
            Some("nt"),
        )
        .unwrap();
        assert_eq!(rendered, r#"tts --out "C:\Users\Me\My Audio\out.mp3""#);
        let quoted = render_command_template(
            "tts --out \"{output_path}\" --dir \"{voice}\"",
            &placeholders(&[
                ("output_path", r"C:\Users\a$b`c\out.mp3"),
                ("voice", "C:\\voices dir\\"),
            ]),
            Some("nt"),
        )
        .unwrap();
        assert_eq!(
            quoted,
            r#"tts --out "C:\Users\a$b`c\out.mp3" --dir "C:\voices dir\\""#
        );
    }

    #[test]
    fn language_and_model_normalization_follow_local_rules() {
        assert_eq!(normalize_local_stt_language(Some("en-US")), "en");
        assert_eq!(normalize_local_stt_language(Some("繁體中文")), "zh");
        assert_eq!(normalize_local_stt_language(Some("not a language")), "en");
        assert_eq!(normalize_local_stt_language(None), "en");
        assert_eq!(normalize_local_stt_model(Some("whisper-1")), "base");
        assert_eq!(normalize_local_stt_model(Some("small")), "small");
        assert_eq!(normalize_local_stt_model(None), "base");
    }
}
