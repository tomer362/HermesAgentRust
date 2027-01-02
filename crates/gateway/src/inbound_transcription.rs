//! Inbound voice-note transcription enrichment.
//!
//! Ports the bounded Rust subset of upstream `gateway/run_inbound_transcription.py` +
//! `gateway/run.py::_event_media_is_stt_input`: STT-eligible voice attachments are deduped by path
//! and content, transcribed through an injectable [`VoiceTranscriber`] seam (the production
//! implementation drives the shared `transcribe_audio` tool with local-command fallback), and
//! replaced in the turn text by the transcript note, the upstream empty-transcript sentinel, or
//! the neutral failure marker. `stt.enabled` gates transcription and `stt.echo_transcripts`
//! drives the once-per-clip `🎙️ "..."` echo.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::inbound_context;
use crate::platform::{MessageEvent, MessageType, SessionSource};
use crate::settings::GatewaySettings;

/// Upstream `_EMPTY_TEXT_PLACEHOLDER` used to drop a Discord empty-content placeholder.
pub const EMPTY_TEXT_PLACEHOLDER: &str = "(The user sent a message with no text content)";

pub const EMPTY_TRANSCRIPT_NOTE: &str = "[The user sent a voice message but it came through empty or inaudible — speech-to-text returned no words. Do not guess at the content; ask the user to resend or type it out.]";

/// The agent-visible audio path embedded in transcript/failure notes (`std::path::absolute`
/// stands in for upstream `to_agent_visible_cache_path`, which is an identity for local backends).
pub fn agent_audio_path(path: &str) -> String {
    std::path::absolute(Path::new(path))
        .map(|absolute| absolute.display().to_string())
        .unwrap_or_else(|_| path.to_owned())
}

pub fn transcript_note(transcript: &str, path: &str) -> String {
    format!(
        "\"{transcript}\"\n[User sent audio: {}]",
        agent_audio_path(path)
    )
}

pub fn untranscribed_audio_note(path: &str) -> String {
    format!(
        "[voice message could not be transcribed automatically; the audio is available at: {}]",
        agent_audio_path(path)
    )
}

pub fn stt_disabled_note(path: &str) -> String {
    format!(
        "[The user sent a voice message: {}]",
        agent_audio_path(path)
    )
}

/// Upstream `gateway.voice.transcript_echo_short`.
pub fn transcript_echo_text(transcript: &str) -> String {
    format!("🎙️ \"{transcript}\"")
}

/// Injectable voice-note transcription seam. `Ok` carries the transcript (possibly empty for
/// silence); `Err` means the configured provider failed for this clip.
#[async_trait]
pub trait VoiceTranscriber: Send + Sync {
    async fn transcribe(&self, profile: &Path, path: &Path) -> Result<String, String>;
}

/// Production transcriber backed by the shared speech tool + local STT fallback.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolsVoiceTranscriber;

#[async_trait]
impl VoiceTranscriber for ToolsVoiceTranscriber {
    async fn transcribe(&self, profile: &Path, path: &Path) -> Result<String, String> {
        hermes_tools::speech::transcribe_audio_file(profile, &path.display().to_string()).await
    }
}

/// Whether a voice-note attachment enters automatic STT (upstream `_event_media_is_stt_input`):
/// `AUDIO`/`DOCUMENT` messages are file attachments, never auto-transcribed; otherwise a per-
/// attachment `audio/*` MIME wins, and an unknown/octet-stream MIME follows a `VOICE` message.
pub fn is_stt_audio_attachment(event: &MessageEvent, index: usize) -> bool {
    let Some(attachment) = event.media.get(index) else {
        return false;
    };
    if matches!(
        event.message_type,
        MessageType::Audio | MessageType::Document
    ) {
        return false;
    }
    let mime = attachment
        .mime_type
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let split_mime = mime.split(';').next().unwrap_or("").trim();
    if split_mime.starts_with("audio/") {
        return true;
    }
    let voice = event.message_type == MessageType::Voice || attachment.kind == MessageType::Voice;
    voice && matches!(split_mime, "" | "application/octet-stream")
}

pub fn stt_audio_indices(event: &MessageEvent) -> Vec<usize> {
    (0..event.media.len())
        .filter(|index| is_stt_audio_attachment(event, *index))
        .collect()
}

fn file_digest(path: &str) -> Option<[u8; 32]> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

/// Order-preserving dedupe by path, then by content for same-size files: one clip can reach a
/// turn through two routes under two cache paths and would otherwise be transcribed twice.
/// Unreadable paths keep path identity so a failed probe never drops a distinct clip.
pub fn dedupe_audio_paths(paths: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for path in paths {
        if !unique.contains(path) {
            unique.push(path.clone());
        }
    }
    let mut by_size: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, path) in unique.iter().enumerate() {
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.is_file()
        {
            by_size.entry(metadata.len()).or_default().push(index);
        }
    }
    let mut duplicates = BTreeSet::new();
    for group in by_size.values().filter(|group| group.len() > 1) {
        let mut seen = BTreeSet::new();
        for index in group {
            let Some(digest) = file_digest(&unique[*index]) else {
                continue;
            };
            if !seen.insert(digest) {
                duplicates.insert(*index);
            }
        }
    }
    unique
        .into_iter()
        .enumerate()
        .filter_map(|(index, path)| (!duplicates.contains(&index)).then_some(path))
        .collect()
}

/// Enrich one inbound event's turn text with voice-note transcripts. Returns the prepared turn
/// text (attachment notes + reply pointer + typed text) and the successful transcripts in clip
/// order for the optional chat echo.
pub async fn enrich_inbound_text(
    profile: &Path,
    settings: &GatewaySettings,
    event: &MessageEvent,
    source: &SessionSource,
    transcriber: &dyn VoiceTranscriber,
) -> (String, Vec<String>) {
    let indices = stt_audio_indices(event);
    if indices.is_empty() {
        return (
            inbound_context::prepare_inbound_text(event, source),
            Vec::new(),
        );
    }
    let paths: Vec<String> = indices
        .iter()
        .map(|index| event.media[*index].location.clone())
        .collect();
    let unique = dedupe_audio_paths(&paths);
    let mut notes_by_path: BTreeMap<String, String> = BTreeMap::new();
    let mut transcripts = Vec::new();
    for path in &unique {
        if !settings.stt_enabled {
            notes_by_path.insert(path.clone(), stt_disabled_note(path));
            continue;
        }
        match transcriber.transcribe(profile, Path::new(path)).await {
            Ok(transcript) if transcript.trim().is_empty() => {
                notes_by_path.insert(path.clone(), EMPTY_TRANSCRIPT_NOTE.to_owned());
            }
            Ok(transcript) => {
                let transcript = transcript.trim().to_owned();
                notes_by_path.insert(path.clone(), transcript_note(&transcript, path));
                transcripts.push(transcript);
            }
            Err(_) => {
                notes_by_path.insert(path.clone(), untranscribed_audio_note(path));
            }
        }
    }
    let mut overrides = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (index, path) in indices.iter().zip(paths.iter()) {
        let note = if seen.insert(path.clone()) {
            notes_by_path.get(path).cloned().unwrap_or_default()
        } else {
            String::new()
        };
        overrides.insert(*index, note);
    }
    (
        inbound_context::prepare_inbound_text_with_attachment_notes(event, source, &overrides),
        transcripts,
    )
}

/// Upstream `_prepend_media_prefix`: prefix the voice notes onto the user's text, dropping the
/// redundant Discord empty-content placeholder.
pub fn prepend_media_prefix(prefix: &str, user_text: &str) -> String {
    if !user_text.is_empty() && user_text.trim() != EMPTY_TEXT_PLACEHOLDER {
        format!("{prefix}\n\n{user_text}")
    } else {
        prefix.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{MediaAttachment, PlatformId};
    use serde_json::json;
    use std::sync::Mutex;

    struct FakeTranscriber {
        calls: Mutex<Vec<String>>,
        reply: Result<String, String>,
    }

    impl FakeTranscriber {
        fn new(reply: Result<&str, &str>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                reply: reply.map(str::to_owned).map_err(str::to_owned),
            }
        }
    }

    #[async_trait]
    impl VoiceTranscriber for FakeTranscriber {
        async fn transcribe(&self, _profile: &Path, path: &Path) -> Result<String, String> {
            self.calls.lock().unwrap().push(path.display().to_string());
            self.reply.clone()
        }
    }

    fn source() -> SessionSource {
        SessionSource::new(PlatformId::new("telegram"), "42")
    }

    fn voice_event(text: &str, location: &str) -> MessageEvent {
        let mut event = MessageEvent::text(source(), text);
        event.message_type = MessageType::Voice;
        event.media.push(MediaAttachment {
            kind: MessageType::Voice,
            location: location.to_owned(),
            mime_type: Some("audio/ogg".to_owned()),
            file_name: Some("voice.ogg".to_owned()),
        });
        event
    }

    fn settings(enabled: bool, echo: bool) -> GatewaySettings {
        GatewaySettings::from_config(
            &json!({"stt": {"enabled": enabled, "echo_transcripts": echo}}),
            &|_| None,
        )
    }

    #[test]
    fn stt_input_classification_matches_upstream_audio_rules() {
        let mut event = voice_event("", "voice.ogg");
        assert_eq!(stt_audio_indices(&event), vec![0]);

        // A VOICE message's photo/PDF never enters STT; unknown MIME follows VOICE.
        event.media.push(MediaAttachment {
            kind: MessageType::Photo,
            location: "photo.png".into(),
            mime_type: Some("image/png".into()),
            file_name: None,
        });
        event.media.push(MediaAttachment {
            kind: MessageType::Voice,
            location: "unknown.bin".into(),
            mime_type: None,
            file_name: None,
        });
        assert_eq!(stt_audio_indices(&event), vec![0, 2]);

        let mut audio_file = voice_event("", "clip.mp3");
        audio_file.message_type = MessageType::Audio;
        audio_file.media[0].mime_type = Some("audio/mpeg".into());
        assert!(stt_audio_indices(&audio_file).is_empty());

        let mut document = voice_event("", "clip.ogg");
        document.message_type = MessageType::Document;
        assert!(stt_audio_indices(&document).is_empty());
    }

    #[test]
    fn dedupe_audio_paths_preserves_order_and_drops_same_content_under_other_paths() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a.ogg");
        let second = temp.path().join("b.ogg");
        let other = temp.path().join("other.ogg");
        std::fs::write(&first, b"same-bytes").unwrap();
        std::fs::write(&second, b"same-bytes").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let paths = vec![
            first.display().to_string(),
            second.display().to_string(),
            first.display().to_string(),
            other.display().to_string(),
        ];
        let deduped = dedupe_audio_paths(&paths);
        assert_eq!(
            deduped,
            vec![first.display().to_string(), other.display().to_string()]
        );
    }

    #[test]
    fn notes_follow_upstream_copy_and_settings_parse() {
        let absolute = agent_audio_path("voice.ogg");
        assert_eq!(
            transcript_note("hello", "voice.ogg"),
            format!("\"hello\"\n[User sent audio: {absolute}]")
        );
        assert_eq!(
            untranscribed_audio_note("voice.ogg"),
            format!(
                "[voice message could not be transcribed automatically; the audio is available at: {absolute}]"
            )
        );
        assert_eq!(transcript_echo_text("hello"), "🎙️ \"hello\"");
        let defaults = GatewaySettings::from_config(&json!({}), &|_| None);
        assert!(defaults.stt_enabled);
        assert!(defaults.stt_echo_transcripts);
        let disabled = settings(false, false);
        assert!(!disabled.stt_enabled);
        assert!(!disabled.stt_echo_transcripts);
        let flat = GatewaySettings::from_config(
            &json!({"stt_enabled": false, "stt_echo_transcripts": "off"}),
            &|_| None,
        );
        assert!(!flat.stt_enabled);
        assert!(!flat.stt_echo_transcripts);
    }

    #[tokio::test]
    async fn enrich_replaces_voice_notes_with_transcript_empty_and_failure_markers() {
        let temp = tempfile::tempdir().unwrap();
        let clip = temp.path().join("voice.ogg");
        std::fs::write(&clip, b"clip").unwrap();
        let location = clip.display().to_string();
        let event = voice_event("what did I say?", &location);
        let transcriber = FakeTranscriber::new(Ok("  hello there  "));
        let (text, transcripts) = enrich_inbound_text(
            temp.path(),
            &settings(true, true),
            &event,
            &source(),
            &transcriber,
        )
        .await;
        assert_eq!(transcripts, vec!["hello there".to_owned()]);
        assert_eq!(
            text,
            format!(
                "\"hello there\"\n[User sent audio: {}]\n\nwhat did I say?",
                agent_audio_path(&location)
            )
        );
        assert_eq!(transcriber.calls.lock().unwrap().len(), 1);

        // Empty transcript emits the upstream sentinel and is not echoed.
        let empty = FakeTranscriber::new(Ok("   "));
        let (text, transcripts) = enrich_inbound_text(
            temp.path(),
            &settings(true, true),
            &event,
            &source(),
            &empty,
        )
        .await;
        assert!(transcripts.is_empty());
        assert!(text.starts_with(EMPTY_TRANSCRIPT_NOTE), "{text}");

        // Provider failure leaves the neutral marker.
        let failing = FakeTranscriber::new(Err("provider down"));
        let (text, transcripts) = enrich_inbound_text(
            temp.path(),
            &settings(true, true),
            &event,
            &source(),
            &failing,
        )
        .await;
        assert!(transcripts.is_empty());
        assert!(text.starts_with("[voice message could not be transcribed automatically"));
        assert!(text.contains(&agent_audio_path(&location)));

        // STT disabled never calls the transcriber and keeps the audio path note.
        let disabled = FakeTranscriber::new(Ok("should not run"));
        let (text, transcripts) = enrich_inbound_text(
            temp.path(),
            &settings(false, true),
            &event,
            &source(),
            &disabled,
        )
        .await;
        assert!(transcripts.is_empty());
        assert_eq!(
            text,
            format!(
                "[The user sent a voice message: {}]\n\nwhat did I say?",
                agent_audio_path(&location)
            )
        );
        assert!(disabled.calls.lock().unwrap().is_empty());

        // Duplicate content is transcribed once and the duplicate attachment note is dropped.
        let copy = temp.path().join("copy.ogg");
        std::fs::write(&copy, b"clip").unwrap();
        let mut duplicated = event.clone();
        duplicated.media.push(MediaAttachment {
            kind: MessageType::Voice,
            location: copy.display().to_string(),
            mime_type: Some("audio/ogg".into()),
            file_name: None,
        });
        let once = FakeTranscriber::new(Ok("only once"));
        let (text, transcripts) = enrich_inbound_text(
            temp.path(),
            &settings(true, true),
            &duplicated,
            &source(),
            &once,
        )
        .await;
        assert_eq!(transcripts, vec!["only once".to_owned()]);
        assert_eq!(once.calls.lock().unwrap().len(), 1);
        assert_eq!(text.matches("only once").count(), 1);
    }
}
