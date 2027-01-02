//! Dashboard speech config schema select options.
//!
//! Bounded port of the speech entries in upstream `hermes_cli/web_server_config.py`
//! (`_SCHEMA_OVERRIDES` `tts.provider`, `stt.provider`, `stt.*.model`/`stt.openai.streaming_model`
//! selects and the per-request `_schema_with_dynamic_provider_options` custom provider merge):
//! provider options combine the built-in rows with command-type providers from the profile's
//! `tts.providers`/`stt.providers` config, enabled media plugin manifests, and the currently
//! selected provider so a custom active name stays selectable.

use std::collections::BTreeSet;
use std::path::Path;

use hermes_config::media::MediaConfig;
use hermes_tools::media_providers::{MediaPluginKind, discover_media_plugins};
use serde_json::{Map, Value, json};

pub(super) const TTS_PROVIDER_OPTIONS: [&str; 11] = [
    "edge",
    "elevenlabs",
    "openai",
    "xai",
    "minimax",
    "mistral",
    "gemini",
    "neutts",
    "kittentts",
    "piper",
    "deepinfra",
];

pub(super) const STT_PROVIDER_OPTIONS: [&str; 9] = [
    "local",
    "local_command",
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
    "nous",
];

/// Upstream `STT_MODEL_CATALOG` keyed to the dashboard select fields.
pub(super) const STT_MODEL_SELECTS: [(&str, &[&str]); 7] = [
    (
        "stt.local.model",
        &["base", "tiny", "small", "medium", "large-v3", "turbo"],
    ),
    (
        "stt.groq.model",
        &["whisper-large-v3-turbo", "whisper-large-v3"],
    ),
    (
        "stt.openai.model",
        &[
            "whisper-1",
            "gpt-4o-mini-transcribe",
            "gpt-4o-transcribe",
            "gpt-transcribe",
        ],
    ),
    (
        "stt.openai.streaming_model",
        &[
            "gpt-live-transcribe",
            "gpt-transcribe",
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
        ],
    ),
    (
        "stt.mistral.model",
        &["voxtral-mini-latest", "voxtral-mini-2602"],
    ),
    (
        "stt.xai.model",
        &["grok-voice-transcribe-2.0", "grok-voice-transcribe-1.0"],
    ),
    ("stt.elevenlabs.model_id", &["scribe_v2", "scribe_v1"]),
];

fn custom_provider_options(
    builtins: &[&str],
    configured_providers: &[String],
    plugin_names: &[String],
    active: &str,
) -> Vec<String> {
    let mut names: Vec<String> = builtins.iter().map(|name| (*name).to_owned()).collect();
    let mut seen: BTreeSet<String> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    for candidate in configured_providers
        .iter()
        .map(String::as_str)
        .chain(plugin_names.iter().map(String::as_str))
        .chain(std::iter::once(active))
    {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            names.push(trimmed.to_owned());
        }
    }
    names
}

fn set_select(fields: &mut Map<String, Value>, key: &str, description: &str, options: Vec<String>) {
    if let Some(field) = fields.get_mut(key).and_then(Value::as_object_mut) {
        field.insert("type".to_owned(), json!("select"));
        field.insert("description".to_owned(), json!(description));
        field.insert("options".to_owned(), json!(options));
    }
}

/// Apply the speech select overrides (`tts.provider`, `stt.provider`, static STT model catalogs)
/// to the schema `fields` map built from `DEFAULT_CONFIG`.
pub(super) fn apply_speech_schema(fields: &mut Map<String, Value>, profile: &Path) {
    let raw = hermes_config::profile_config::read_config(profile).unwrap_or_default();
    let media = MediaConfig::parse(&raw).unwrap_or_default();
    let plugins = discover_media_plugins(profile);
    let plugin_names = |kind: MediaPluginKind| -> Vec<String> {
        plugins
            .iter()
            .filter(|plugin| plugin.kind == kind && plugin.enabled)
            .map(|plugin| plugin.name.clone())
            .collect()
    };
    let tts_options = custom_provider_options(
        &TTS_PROVIDER_OPTIONS,
        &media.tts.providers.keys().cloned().collect::<Vec<_>>(),
        &plugin_names(MediaPluginKind::Tts),
        &media.tts.provider,
    );
    let stt_options = custom_provider_options(
        &STT_PROVIDER_OPTIONS,
        &media.stt.providers.keys().cloned().collect::<Vec<_>>(),
        &plugin_names(MediaPluginKind::Stt),
        &media.stt.provider,
    );
    set_select(
        fields,
        "tts.provider",
        "Text-to-speech provider",
        tts_options,
    );
    set_select(
        fields,
        "stt.provider",
        "Speech-to-text provider",
        stt_options,
    );
    for (key, options) in STT_MODEL_SELECTS {
        let descriptions = match key {
            "stt.local.model" => "Local faster-whisper model size",
            "stt.groq.model" => "Groq Whisper model",
            "stt.openai.model" => "OpenAI transcription model",
            "stt.openai.streaming_model" => "OpenAI live transcription model (stt.streaming)",
            "stt.mistral.model" => "Mistral Voxtral transcription model",
            "stt.xai.model" => "xAI transcription model",
            "stt.elevenlabs.model_id" => "ElevenLabs Scribe model",
            _ => key,
        };
        set_select(
            fields,
            key,
            descriptions,
            options.iter().map(|value| (*value).to_owned()).collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_options_merge_command_providers_plugins_and_active() {
        let options = custom_provider_options(
            &["edge", "openai"],
            &["my-cli".to_owned(), "openai".to_owned()],
            &["plugin-tts".to_owned()],
            "active-tts",
        );
        assert_eq!(
            options,
            vec!["edge", "openai", "my-cli", "plugin-tts", "active-tts"]
        );
        let dedup = custom_provider_options(&["local"], &["Local".to_owned()], &[], "");
        assert_eq!(dedup, vec!["local"]);
    }

    #[test]
    fn apply_schema_populates_speech_select_options_from_profile_config() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.yaml"),
            "plugins:\n  enabled: [tts/plug]\ntts:\n  provider: custom-tts\n  providers:\n    custom-tts:\n      type: command\n      command: \"custom {{text}}\"\nstt:\n  provider: local\n",
        )
        .unwrap();
        let plugin = temp.path().join("plugins/tts/plug/plugin.yaml");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(
            plugin,
            "name: plug\nversion: 1.0.0\ndescription: plugin tts\nkind: backend\n",
        )
        .unwrap();
        let mut fields = Map::new();
        for key in [
            "tts.provider",
            "stt.provider",
            "stt.local.model",
            "stt.openai.streaming_model",
        ] {
            fields.insert(key.to_owned(), json!({"key": key, "type": "string"}));
        }
        apply_speech_schema(&mut fields, temp.path());
        let tts = fields["tts.provider"].as_object().unwrap();
        assert_eq!(tts["type"], json!("select"));
        let tts_options: Vec<&str> = tts["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(tts_options.contains(&"deepinfra"), "{tts_options:?}");
        assert!(tts_options.contains(&"custom-tts"), "{tts_options:?}");
        assert!(tts_options.contains(&"plug"), "{tts_options:?}");
        let stt = fields["stt.provider"].as_object().unwrap();
        assert_eq!(stt["type"], json!("select"));
        let stt_options: Vec<&str> = stt["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(stt_options.contains(&"local_command"), "{stt_options:?}");
        assert!(stt_options.contains(&"deepinfra"), "{stt_options:?}");
        assert_eq!(
            fields["stt.local.model"]["options"],
            json!(["base", "tiny", "small", "medium", "large-v3", "turbo"])
        );
        assert!(
            fields["stt.openai.streaming_model"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "gpt-live-transcribe")
        );
    }
}
