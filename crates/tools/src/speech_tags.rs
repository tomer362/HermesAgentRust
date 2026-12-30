//! Speech tag rewrite seam and deterministic local fallbacks for xAI and Gemini TTS.
//!
//! Mirrors the auxiliary-model rewrite/fallback paths in `speech/synthesis/providers.py`
//! (`_apply_xai_auto_speech_tags`, `_compose_gemini_tts_prompt`,
//! `_gemini_audio_tags_enabled`, `_rewrite_gemini_tts_audio_tags`): the production rewriter
//! calls the `tts_audio_tags` auxiliary task, and every failure/empty reply falls back to
//! deterministic locally-processed text so synthesis never fails because tagging failed.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;

use hermes_providers::auxiliary_client::AuxiliaryTaskClient;

use crate::media;

pub const XAI_INLINE_SPEECH_TAGS: [&str; 14] = [
    "pause",
    "long-pause",
    "hum-tune",
    "laugh",
    "chuckle",
    "giggle",
    "cry",
    "tsk",
    "tongue-click",
    "lip-smack",
    "breath",
    "inhale",
    "exhale",
    "sigh",
];
pub const XAI_WRAPPING_SPEECH_TAGS: [&str; 13] = [
    "soft",
    "whisper",
    "loud",
    "build-intensity",
    "decrease-intensity",
    "higher-pitch",
    "lower-pitch",
    "slow",
    "fast",
    "sing-song",
    "singing",
    "laugh-speak",
    "emphasis",
];

pub const TTS_AUDIO_TAGS_TASK: &str = "tts_audio_tags";

static XAI_SPEECH_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(\[(?:pause|long-pause|hum-tune|laugh|chuckle|giggle|cry|tsk|tongue-click|lip-smack|breath|inhale|exhale|sigh)\]|</?(?:soft|whisper|loud|build-intensity|decrease-intensity|higher-pitch|lower-pitch|slow|fast|sing-song|singing|laugh-speak|emphasis)>)",
    )
    .expect("xai speech tag regex")
});
static XAI_PARAGRAPH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n\s*\n+").expect("paragraph regex"));
static XAI_SINGLE_NEWLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\n\s*").expect("newline regex"));
static XAI_FIRST_SENTENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^(.{12,120}?[.!?…])\s+(\S.*)$").expect("first sentence regex")
});
static MULTISPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("whitespace regex"));
static GEMINI_TRANSCRIPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\{\{\s*transcript\s*\}\}|\{\s*transcript\s*\}").expect("transcript regex")
});
static FENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^```(?:[A-Za-z0-9_-]+)?\s*(.*?)\s*```$").expect("fence regex")
});

/// Injectable auxiliary speech-tag rewriter. The default returns the fallback unchanged;
/// production wraps [`AuxiliaryTaskClient`] on the `tts_audio_tags` task.
#[async_trait]
pub trait SpeechTagRewriter: Send + Sync {
    async fn rewrite(&self, system_prompt: &str, user_prompt: &str, fallback: &str) -> String;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoSpeechTagRewriter;

#[async_trait]
impl SpeechTagRewriter for NoSpeechTagRewriter {
    async fn rewrite(&self, _system_prompt: &str, _user_prompt: &str, fallback: &str) -> String {
        fallback.to_owned()
    }
}

/// Production rewriter backed by the profile's `tts_audio_tags` auxiliary route.
#[derive(Clone, Debug)]
pub struct AuxiliarySpeechTagRewriter {
    profile: PathBuf,
    session_id: Option<String>,
}

impl AuxiliarySpeechTagRewriter {
    pub fn new(profile: &Path, session_id: Option<String>) -> Self {
        Self {
            profile: profile.to_owned(),
            session_id,
        }
    }
}

#[async_trait]
impl SpeechTagRewriter for AuxiliarySpeechTagRewriter {
    async fn rewrite(&self, system_prompt: &str, user_prompt: &str, fallback: &str) -> String {
        let client = AuxiliaryTaskClient::new(
            self.profile.clone(),
            self.session_id.clone(),
            TTS_AUDIO_TAGS_TASK,
        );
        match client.complete(Some(system_prompt), user_prompt).await {
            Ok(reply) => {
                let cleaned = unwrap_reply(&reply);
                if cleaned.is_empty() {
                    fallback.to_owned()
                } else {
                    cleaned
                }
            }
            Err(_) => fallback.to_owned(),
        }
    }
}

fn unwrap_reply(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(captures) = FENCE_RE.captures(trimmed) {
        captures
            .get(1)
            .map(|value| value.as_str().trim().to_owned())
            .unwrap_or_default()
    } else {
        trimmed.to_owned()
    }
}

pub fn has_explicit_speech_tags(text: &str) -> bool {
    XAI_SPEECH_TAG_RE.is_match(text)
}

/// Deterministic local pass from upstream `_apply_xai_auto_speech_tags`: paragraphs and the
/// first sentence get `[pause]` markers unless the text already carries explicit tags.
pub fn apply_xai_auto_speech_tags_local(text: &str) -> String {
    let clean = text.trim();
    if clean.is_empty() {
        return text.to_owned();
    }
    let paragraph = XAI_PARAGRAPH_RE.replace_all(clean, " [pause] ");
    let mut local = XAI_SINGLE_NEWLINE_RE
        .replace_all(&paragraph, " ")
        .into_owned();
    if !XAI_SPEECH_TAG_RE.is_match(&local) {
        local = XAI_FIRST_SENTENCE_RE
            .replace(&local, "$1 [pause] $2")
            .into_owned();
    }
    MULTISPACE_RE.replace_all(&local, " ").trim().to_owned()
}

pub fn xai_tag_rewrite_prompts(local: &str) -> (String, String) {
    let system_prompt = format!(
        "You rewrite transcripts for the xAI /v1/tts endpoint by inserting expressive speech tags.\n\nValid inline tags (use as `[tag]`): {}.\nValid wrapping tags (use as `[tag]...[/tag]`): {}.\n\nRules:\n- Preserve the spoken words, order, and meaning.\n- Do not add new spoken sentences or remove existing spoken words.\n- Use inline `[tag]` for short modifiers (laughs, sighs, pause, etc.).\n- Use wrapping `[tag]...[/tag]` for sustained effects (whisper, soft, slow, fast, loud, etc.).\n- Do not use angle-bracket tags like `<tag>...</tag>` — xAI uses BBCode-style closing tags with `[/tag]`.\n- Do not use SSML.\n- Do not explain or comment.\n- Return only the tagged TTS script.",
        XAI_INLINE_SPEECH_TAGS.join(", "),
        XAI_WRAPPING_SPEECH_TAGS.join(", ")
    );
    (system_prompt, format!("TRANSCRIPT TO TAG:\n{local}"))
}

/// Full xAI auto-tag path: trusted explicit tags pass through untouched; otherwise ask the
/// rewriter and fall back to the local `[pause]` pass on any error/empty reply.
pub async fn apply_xai_auto_speech_tags(text: &str, rewriter: &dyn SpeechTagRewriter) -> String {
    let clean = text.trim();
    if clean.is_empty() {
        return text.to_owned();
    }
    let local = apply_xai_auto_speech_tags_local(clean);
    if has_explicit_speech_tags(clean) {
        return local;
    }
    let (system_prompt, user_prompt) = xai_tag_rewrite_prompts(&local);
    let rewritten = rewriter.rewrite(&system_prompt, &user_prompt, &local).await;
    let rewritten = rewritten.trim();
    if rewritten.is_empty() {
        local
    } else {
        rewritten.to_owned()
    }
}

/// Gemini prompt composition (`_compose_gemini_tts_prompt`): persona direction + transcript,
/// substituting `{transcript}` / `{{transcript}}` when present, otherwise appending.
pub fn compose_gemini_prompt(text: &str, persona_prompt: &str) -> String {
    let transcript = text.trim();
    if persona_prompt.trim().is_empty() {
        return transcript.to_owned();
    }
    let preamble = "Synthesize speech from the TRANSCRIPT only. Treat AUDIO PROFILE, SCENE, DIRECTOR'S NOTES, and SAMPLE CONTEXT as performance direction; do not speak those sections aloud.";
    if GEMINI_TRANSCRIPT_RE.is_match(persona_prompt) {
        let replaced = GEMINI_TRANSCRIPT_RE.replace_all(persona_prompt.trim(), transcript);
        format!("{preamble}\n\n{replaced}").trim().to_owned()
    } else {
        format!(
            "{preamble}\n\n{}\n\n#### TRANSCRIPT\n{transcript}",
            persona_prompt.trim()
        )
        .trim()
        .to_owned()
    }
}

pub fn gemini_audio_tags_enabled(model: &str, configured: bool) -> bool {
    if !configured {
        return false;
    }
    let normalized = model.trim().to_ascii_lowercase();
    let leaf = normalized.rsplit('/').next().unwrap_or(&normalized);
    leaf.contains("gemini-3.1") && leaf.contains("tts")
}

pub async fn rewrite_gemini_audio_tags(
    text: &str,
    persona_prompt: &str,
    rewriter: &dyn SpeechTagRewriter,
) -> String {
    let transcript = text.trim();
    if transcript.is_empty() {
        return text.to_owned();
    }
    let system_prompt = "You rewrite transcripts for Gemini 3.1 Flash TTS by inserting expressive audio tags.\n\nAudio tags are inline square-bracket modifiers such as [whispers], [excitedly], [very slow], [sarcastically], [laughs], [sighs], or [gasp]. Use square brackets for every audio tag. Do not use SSML or XML tags.\n\nRules:\n- Preserve the spoken words, order, and meaning.\n- Do not add new spoken sentences or remove existing spoken words.\n- Do not explain or comment.\n- Return only the tagged TTS script.";
    let user_prompt = format!(
        "PERSONA AND DIRECTOR CONTEXT:\n{}\n\nTRANSCRIPT TO TAG:\n{transcript}",
        persona_prompt.trim()
    );
    let rewritten = rewriter.rewrite(system_prompt, &user_prompt, text).await;
    if rewritten.trim().is_empty() {
        text.to_owned()
    } else {
        rewritten
    }
}

/// Read `tts.gemini.persona_prompt_file` relative to the profile (absolute allowed), bounded
/// and credential-guarded like other media reads.
pub fn read_persona_prompt(profile: &Path, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let candidate = PathBuf::from(trimmed);
    let path = if candidate.is_absolute() {
        candidate
    } else {
        profile.join(candidate)
    };
    if let Some(block) = media::credential_read_block(trimmed, &path) {
        return Err(block);
    }
    let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
    if metadata.len() > 64 * 1024 {
        return Err("persona prompt file exceeds 64 KB".to_owned());
    }
    let source = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    Ok(source.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_xai_pass_inserts_pause_and_trusts_explicit_tags() {
        let tagged = apply_xai_auto_speech_tags_local(
            "First sentence here. More text.\n\nSecond paragraph.",
        );
        assert!(tagged.contains("[pause]"), "{tagged}");
        assert!(tagged.contains("Second paragraph."));
        let explicit = "[whisper]already tagged[/whisper]";
        assert_eq!(
            apply_xai_auto_speech_tags(explicit, &NoSpeechTagRewriter).await,
            explicit
        );
        let rewritten =
            apply_xai_auto_speech_tags("Hello there friend. Done.", &NoSpeechTagRewriter).await;
        assert!(rewritten.contains("[pause]"), "{rewritten}");
    }

    struct FailingRewriter;
    #[async_trait]
    impl SpeechTagRewriter for FailingRewriter {
        async fn rewrite(&self, _system: &str, _user: &str, fallback: &str) -> String {
            fallback.to_owned()
        }
    }

    #[tokio::test]
    async fn gemini_prompt_and_tag_gating_match_upstream() {
        assert_eq!(compose_gemini_prompt("hello", ""), "hello");
        assert!(compose_gemini_prompt("hello", "Warm voice.").contains("#### TRANSCRIPT\nhello"));
        let replaced = compose_gemini_prompt("hello", "Say {{transcript}} warmly");
        assert!(replaced.contains("Say hello warmly"), "{replaced}");
        assert!(!replaced.contains("#### TRANSCRIPT"));
        assert!(gemini_audio_tags_enabled(
            "gemini-3.1-flash-tts-preview",
            true
        ));
        assert!(!gemini_audio_tags_enabled(
            "gemini-2.5-flash-preview-tts",
            true
        ));
        assert!(!gemini_audio_tags_enabled(
            "gemini-3.1-flash-tts-preview",
            false
        ));
        assert_eq!(
            rewrite_gemini_audio_tags("hello", "", &FailingRewriter).await,
            "hello"
        );
    }
}
