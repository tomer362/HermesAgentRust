//! Slack inbound audio/voice-clip classification helpers.
//!
//! Ports `_resolve_slack_audio_ext`, `_is_slack_voice_clip`, `_SLACK_AUDIO_MIME_TO_EXT`,
//! `_SLACK_EXT_TO_AUDIO_MIME` and `_slack_file_kind` from upstream
//! `plugins/platforms/slack/adapter.py`: Slack in-app voice messages are MP4/AAC containers
//! (`audio/mp4`, `audio_message*.mp4`) and are sometimes mislabeled `video/mp4`; they must cache
//! with a container-matching STT-accepted extension and route as audio, not video.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlackFileKind {
    Image,
    Audio,
    VoiceClip,
    Video,
    Document,
}

const STT_SUPPORTED_EXTS: [&str; 9] = [
    ".mp3", ".mp4", ".mpeg", ".mpga", ".m4a", ".wav", ".webm", ".ogg", ".aac",
];
const STT_SUPPORTED_EXTS_EXTRA: &str = ".flac";

fn audio_mime_to_ext(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "audio/ogg" | "audio/opus" => ".ogg",
        "audio/mpeg" | "audio/mp3" => ".mp3",
        "audio/wav" | "audio/x-wav" => ".wav",
        "audio/webm" => ".webm",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" | "audio/aac" => ".m4a",
        "audio/flac" | "audio/x-flac" => ".flac",
        _ => return None,
    })
}

/// Pick a cache extension matching an inbound audio file's bytes. Order: STT-accepted filename
/// extension, mimetype lookup, `.m4a` fallback (never a misleading `.ogg`).
pub(super) fn resolve_slack_audio_ext(file_obj: &Value, mimetype: &str) -> String {
    let name = file_obj.get("name").and_then(Value::as_str).unwrap_or("");
    if let Some((_, extension)) = name.rsplit_once('.') {
        let candidate = format!(".{}", extension.trim().to_ascii_lowercase());
        if STT_SUPPORTED_EXTS.contains(&candidate.as_str()) || candidate == STT_SUPPORTED_EXTS_EXTRA
        {
            return candidate;
        }
    }
    let normalized = mimetype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    audio_mime_to_ext(&normalized).unwrap_or(".m4a").to_owned()
}

/// True for audio-only voice clips (`slack_audio` subtype or `audio_message*` name). Slack
/// sometimes labels them `video/mp4`; `slack_video` clips keep their video track and stay video.
pub(super) fn is_slack_voice_clip(file_obj: &Value) -> bool {
    let subtype = file_obj
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if subtype == "slack_audio" {
        return true;
    }
    file_obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .starts_with("audio_message")
}

/// Cached extension -> `audio/*` mimetype for mislabeled voice clips (STT keys on `audio/`).
pub(super) fn ext_to_audio_mime(ext: &str) -> String {
    match ext.trim().to_ascii_lowercase().as_str() {
        ".mp4" | ".m4a" => "audio/mp4",
        ".mp3" | ".mpeg" | ".mpga" => "audio/mpeg",
        ".wav" => "audio/wav",
        ".webm" => "audio/webm",
        ".ogg" | ".opus" => "audio/ogg",
        ".aac" => "audio/aac",
        ".flac" => "audio/flac",
        _ => "audio/mp4",
    }
    .to_owned()
}

/// Upstream `_slack_file_kind`: image / audio / voice clip / video / document from mimetype plus
/// voice-clip heuristics.
pub(super) fn slack_file_kind(file_obj: &Value, mimetype: &str) -> SlackFileKind {
    let normalized = mimetype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if normalized.starts_with("image/") {
        return SlackFileKind::Image;
    }
    if normalized.starts_with("audio/") {
        return SlackFileKind::Audio;
    }
    if normalized.starts_with("video/") {
        return if is_slack_voice_clip(file_obj) {
            SlackFileKind::VoiceClip
        } else {
            SlackFileKind::Video
        };
    }
    SlackFileKind::Document
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_extensions_prefer_stt_filename_then_mime_and_never_default_ogg() {
        let voice = json!({"name": "audio_message.mp4", "mimetype": "audio/mp4"});
        let ext = resolve_slack_audio_ext(&voice, "audio/mp4");
        assert!(ext == ".mp4" || ext == ".m4a", "{ext}");
        assert_ne!(ext, ".ogg");
        assert_eq!(
            resolve_slack_audio_ext(&json!({"name": "voice.ogg"}), "audio/ogg"),
            ".ogg"
        );
        assert_eq!(
            resolve_slack_audio_ext(&json!({"name": "clip.bin"}), "audio/webm; codecs=opus"),
            ".webm"
        );
        assert_eq!(
            resolve_slack_audio_ext(&json!({"name": "unknown"}), "application/octet-stream"),
            ".m4a"
        );
    }

    #[test]
    fn voice_clip_detection_keeps_video_clips_video_and_routes_audio() {
        assert!(is_slack_voice_clip(
            &json!({"name": "audio_message.mp4", "subtype": "slack_audio"})
        ));
        assert!(is_slack_voice_clip(
            &json!({"name": "audio_message_2026.mp4"})
        ));
        assert!(!is_slack_voice_clip(
            &json!({"name": "screen_recording.mp4", "subtype": "slack_video"})
        ));
        assert_eq!(
            slack_file_kind(
                &json!({"name": "audio_message.mp4", "subtype": "slack_audio"}),
                "video/mp4"
            ),
            SlackFileKind::VoiceClip
        );
        assert_eq!(
            slack_file_kind(
                &json!({"name": "screen.mp4", "subtype": "slack_video"}),
                "video/mp4"
            ),
            SlackFileKind::Video
        );
        assert_eq!(
            slack_file_kind(&json!({}), "audio/mp4"),
            SlackFileKind::Audio
        );
        assert_eq!(ext_to_audio_mime(".m4a"), "audio/mp4");
        assert_eq!(ext_to_audio_mime(".ogg"), "audio/ogg");
        assert_eq!(ext_to_audio_mime(".weird"), "audio/mp4");
    }
}
