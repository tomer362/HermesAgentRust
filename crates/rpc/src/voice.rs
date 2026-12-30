//! Voice and wake-word RPCs (`voice.toggle`, `voice.record`, `voice.tts`, `wake.*`).
//!
//! Mirrors upstream `tui_gateway/methods_voice.py`: runtime-only voice mode/TTS flags, push-to-
//! talk state, one process-wide wake-word owner per surface, persisted `wake_word.enabled` only on
//! explicit gestures, client-captured PCM `wake.feed` validation, and the status shapes. The
//! audio engine itself is an injectable [`VoiceBackend`] seam; the default fails closed with the
//! upstream "voice module not available" / wake-unavailable refusals.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;
use crate::settings;

const E_UNKNOWN_ACTION: i32 = 4013;
const E_UNKNOWN_RECORD_ACTION: i32 = 4019;
const E_VOICE_OFF: i32 = 4014;
const E_CAPTURE_BUSY: i32 = 4016;
const E_VOICE_UNAVAILABLE: i32 = 5025;
const E_VOICE_MODULE: i32 = 5026;
const E_WAKE_UNAVAILABLE: i32 = 5026;
const WAKE_SAMPLE_RATE: i64 = 16000;
const WAKE_FRAME_LENGTH: i64 = 1280;
const WAKE_MAX_PCM_BYTES: usize = 64000;

#[derive(Clone, Debug, Default)]
pub struct VoiceRequirements {
    pub available: bool,
    pub audio_available: bool,
    pub stt_available: bool,
    pub details: String,
}

#[derive(Clone, Debug, Default)]
pub struct WakeRequirements {
    pub available: bool,
    pub provider: String,
    pub phrase: String,
    pub hint: String,
    pub local_input_available: bool,
}

/// Injectable audio backend before the existing speech stack. The default (`None`) reports every
/// audio capability unavailable and fails record/TTS closed with upstream's module errors.
pub trait VoiceBackend: Send + Sync {
    fn requirements(&self, _profile_root: &Path) -> VoiceRequirements {
        VoiceRequirements {
            available: false,
            audio_available: false,
            stt_available: false,
            details: "voice audio backend unavailable".to_owned(),
        }
    }

    fn wake_requirements(&self, _profile_root: &Path) -> WakeRequirements {
        WakeRequirements {
            available: false,
            provider: "none".to_owned(),
            phrase: String::new(),
            hint: "wake-word audio backend unavailable".to_owned(),
            local_input_available: false,
        }
    }

    /// Start a capture; `Ok(false)` means the mic is busy (upstream `started is False`).
    fn start_recording(&self, _session_id: &str, _config: &Value) -> Result<bool, String> {
        Err("voice module not available — install audio dependencies".to_owned())
    }

    fn stop_recording(&self) -> Result<(), String> {
        Ok(())
    }

    fn speak(&self, _text: &str) -> Result<(), String> {
        Err("voice module not available".to_owned())
    }

    fn start_wake(&self, _config: &Value, _capture: &str) -> Result<(), String> {
        Ok(())
    }

    fn stop_wake(&self) {}

    fn feed_pcm(&self, _pcm: &[u8]) -> bool {
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WakeOwner {
    peer: Option<u64>,
    surface: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct VoiceRuntimeState {
    enabled: bool,
    tts: bool,
    recording_session: Option<String>,
    wake_owner: Option<WakeOwner>,
    wake_listening: bool,
    wake_paused: bool,
    wake_capture: String,
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn config_section(profile_root: &Path, section: &str) -> Map<String, Value> {
    settings::merged_profile_config(profile_root)
        .get(section)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn record_key(profile_root: &Path) -> String {
    config_section(profile_root, "voice")
        .get("record_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .unwrap_or("ctrl+b")
        .to_owned()
}

fn stop_hint(profile_root: &Path) -> String {
    let cfg = config_section(profile_root, "voice");
    let phrases: Vec<String> = match cfg.get("stop_phrases") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_lowercase()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|text| !text.is_empty())
            .collect(),
        Some(Value::String(text)) if !text.trim().is_empty() => vec![text.trim().to_lowercase()],
        None | Some(Value::Null) => vec!["stop".to_owned()],
        _ => vec!["stop".to_owned()],
    };
    match phrases.first() {
        Some(phrase) => format!("Say \"{phrase}\" to end the voice chat."),
        None => String::new(),
    }
}

fn default_backend() -> impl VoiceBackend {
    struct Unavailable;
    impl VoiceBackend for Unavailable {}
    Unavailable
}

fn status_payload(
    profile_root: &Path,
    state: &VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    include_requirements: bool,
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("enabled".to_owned(), json!(state.enabled));
    payload.insert("record_key".to_owned(), json!(record_key(profile_root)));
    payload.insert("tts".to_owned(), json!(state.tts));
    if include_requirements {
        let fallback = default_backend();
        let requirements = backend.unwrap_or(&fallback).requirements(profile_root);
        payload.insert("available".to_owned(), json!(requirements.available));
        payload.insert(
            "audio_available".to_owned(),
            json!(requirements.audio_available),
        );
        payload.insert(
            "stt_available".to_owned(),
            json!(requirements.stt_available),
        );
        payload.insert("details".to_owned(), json!(requirements.details));
    }
    payload
}

pub(crate) fn toggle(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &mut VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "status".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    match action.as_str() {
        "status" => Ok(Value::Object(status_payload(
            profile_root,
            state,
            backend,
            true,
        ))),
        "on" => {
            state.enabled = true;
            let mut payload = status_payload(profile_root, state, backend, false);
            payload.insert("stop_hint".to_owned(), json!(stop_hint(profile_root)));
            Ok(Value::Object(payload))
        }
        "off" => {
            let was_recording = state.recording_session.take().is_some();
            if was_recording {
                let fallback = default_backend();
                let _ = backend.unwrap_or(&fallback).stop_recording();
            }
            state.enabled = false;
            state.tts = false;
            let mut payload = status_payload(profile_root, state, backend, false);
            payload.insert("stop_hint".to_owned(), json!(""));
            Ok(Value::Object(payload))
        }
        "tts" => {
            if !state.enabled {
                return Err(RpcError::new(
                    E_VOICE_OFF,
                    "enable voice mode first: /voice on",
                ));
            }
            state.tts = !state.tts;
            Ok(Value::Object(status_payload(
                profile_root,
                state,
                backend,
                false,
            )))
        }
        other => Err(RpcError::new(
            E_UNKNOWN_ACTION,
            format!("unknown voice action: {other}"),
        )),
    }
}

pub(crate) fn record(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &mut VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "start".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    if action != "start" && action != "stop" {
        return Err(RpcError::new(
            E_UNKNOWN_RECORD_ACTION,
            format!("unknown voice action: {action}"),
        ));
    }
    if state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer != peer_id)
    {
        return Ok(json!({"status": "busy", "reason": "wake_owned"}));
    }
    let session_id = param_string(params, "session_id");
    let fallback = default_backend();
    let backend = backend.unwrap_or(&fallback);
    if action == "stop" {
        if state.recording_session.is_some() {
            backend
                .stop_recording()
                .map_err(|error| RpcError::new(E_VOICE_UNAVAILABLE, error))?;
            state.recording_session = None;
        }
        if state.wake_paused
            && state
                .wake_owner
                .as_ref()
                .is_some_and(|owner| owner.peer == peer_id)
        {
            state.wake_paused = false;
        }
        return Ok(json!({"status": "stopped"}));
    }
    if !state.enabled {
        return Err(RpcError::new(
            E_VOICE_OFF,
            "voice mode is off — enable with /voice on",
        ));
    }
    if let Some(current) = state.recording_session.as_deref()
        && current != session_id
    {
        return Err(RpcError::new(
            E_CAPTURE_BUSY,
            "voice capture is busy in another session",
        ));
    }
    let voice_cfg = Value::Object(config_section(profile_root, "voice"));
    let started = backend
        .start_recording(&session_id, &voice_cfg)
        .map_err(|error| RpcError::new(E_VOICE_UNAVAILABLE, error))?;
    if !started {
        return Ok(json!({"status": "busy"}));
    }
    state.recording_session = Some(session_id);
    if state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id)
        && state.wake_listening
    {
        state.wake_paused = true;
    }
    Ok(json!({"status": "recording"}))
}

pub(crate) fn tts(
    params: &Map<String, Value>,
    backend: Option<&dyn VoiceBackend>,
) -> Result<Value, RpcError> {
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if text.is_empty() {
        return Err(RpcError::new(4020, "text required"));
    }
    let fallback = default_backend();
    backend
        .unwrap_or(&fallback)
        .speak(&text)
        .map_err(|error| RpcError::new(E_VOICE_MODULE, error))?;
    Ok(json!({"status": "speaking"}))
}

fn wake_config(profile_root: &Path) -> Map<String, Value> {
    config_section(profile_root, "wake_word")
}

fn wake_enabled(cfg: &Map<String, Value>) -> bool {
    cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false)
}

fn wake_surface(cfg: &Map<String, Value>) -> String {
    cfg.get("surface")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|surface| !surface.is_empty())
        .unwrap_or("auto")
        .to_owned()
}

fn wake_phrase(cfg: &Map<String, Value>, requirements: &WakeRequirements) -> String {
    cfg.get("phrase")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|phrase| !phrase.is_empty())
        .map(str::to_owned)
        .or_else(|| (!requirements.phrase.is_empty()).then(|| requirements.phrase.clone()))
        .unwrap_or_else(|| "hey hermes".to_owned())
}

fn wake_capture_mode(
    cfg: &Map<String, Value>,
    params: &Map<String, Value>,
    surface: &str,
    requirements: &WakeRequirements,
) -> String {
    let raw = cfg
        .get("capture")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "auto".to_owned());
    if matches!(raw.as_str(), "client" | "remote" | "external") {
        return "client".to_owned();
    }
    let prefer_client = matches!(surface, "gui" | "desktop")
        || params
            .get("client_capture")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if raw != "local" && prefer_client && !requirements.local_input_available {
        "client".to_owned()
    } else {
        "local".to_owned()
    }
}

fn wake_surface_enabled(surface: &str, cfg: &Map<String, Value>) -> bool {
    let want = wake_surface(cfg);
    wake_enabled(cfg) && (want == "auto" || want == surface.trim().to_ascii_lowercase())
}

fn wake_requirements(profile_root: &Path, backend: Option<&dyn VoiceBackend>) -> WakeRequirements {
    let fallback = default_backend();
    backend.unwrap_or(&fallback).wake_requirements(profile_root)
}

fn refused_start(reason: &str, extra: Value) -> Value {
    let mut map = Map::new();
    map.insert("started".to_owned(), json!(false));
    map.insert("reason".to_owned(), json!(reason));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            map.insert(key, value);
        }
    }
    Value::Object(map)
}

pub(crate) fn wake_start(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &mut VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Result<Value, RpcError> {
    let surface = params
        .get("surface")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|surface| !surface.is_empty())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    let mut cfg = wake_config(profile_root);
    let requirements = wake_requirements(profile_root, backend);
    let capture = wake_capture_mode(&cfg, params, &surface, &requirements);
    if !requirements.available {
        return Ok(refused_start(
            "unavailable",
            json!({"hint": requirements.hint, "capture": capture}),
        ));
    }
    let mut enabled_persisted = false;
    if params
        .get("persist")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && !wake_enabled(&cfg)
        && settings::set_value(profile_root, "wake_word.enabled", &json!(true)).is_ok()
    {
        cfg.insert("enabled".to_owned(), json!(true));
        enabled_persisted = true;
    }
    if !wake_surface_enabled(&surface, &cfg) {
        let reason = if !wake_enabled(&cfg) {
            "disabled"
        } else {
            "disabled_for_surface"
        };
        return Ok(refused_start(reason, json!({})));
    }
    if let Some(owner) = state.wake_owner.as_ref()
        && owner.peer != peer_id
    {
        return Ok(refused_start(
            "owned",
            json!({"owner_surface": owner.surface}),
        ));
    }
    let fallback = default_backend();
    backend
        .unwrap_or(&fallback)
        .start_wake(&Value::Object(cfg.clone()), &capture)
        .map_err(|error| RpcError::new(E_WAKE_UNAVAILABLE, error))?;
    state.wake_owner = Some(WakeOwner {
        peer: peer_id,
        surface: surface.clone(),
    });
    state.wake_listening = true;
    state.wake_paused = false;
    state.wake_capture = capture.clone();
    let phrase = wake_phrase(&cfg, &requirements);
    Ok(json!({
        "started": true,
        "phrase": phrase,
        "provider": requirements.provider,
        "owner_surface": surface,
        "enabled_persisted": enabled_persisted,
        "capture": capture,
        "sample_rate": WAKE_SAMPLE_RATE,
        "frame_length": WAKE_FRAME_LENGTH,
    }))
}

pub(crate) fn wake_stop(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &mut VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Value {
    let owner_caller = state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id);
    let stopped = if owner_caller {
        let fallback = default_backend();
        backend.unwrap_or(&fallback).stop_wake();
        state.wake_owner = None;
        state.wake_listening = false;
        state.wake_paused = false;
        true
    } else {
        false
    };
    let mut disabled_persisted = false;
    if params
        .get("persist")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let cfg = wake_config(profile_root);
        if wake_enabled(&cfg)
            && settings::set_value(profile_root, "wake_word.enabled", &json!(false)).is_ok()
        {
            disabled_persisted = true;
        }
    }
    json!({
        "stopped": stopped,
        "reason": if stopped { Value::Null } else { json!("not_owner") },
        "disabled_persisted": disabled_persisted,
    })
}

pub(crate) fn wake_pause(state: &mut VoiceRuntimeState, peer_id: Option<u64>) -> Value {
    let owner_caller = state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id);
    if owner_caller {
        state.wake_paused = true;
    }
    json!({
        "paused": owner_caller,
        "reason": if owner_caller { Value::Null } else { json!("not_owner") },
    })
}

pub(crate) fn wake_resume(state: &mut VoiceRuntimeState, peer_id: Option<u64>) -> Value {
    let owner_caller = state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id);
    let resumed = owner_caller && state.wake_listening;
    if resumed {
        state.wake_paused = false;
    }
    json!({
        "resumed": resumed,
        "reason": if resumed { Value::Null } else { json!("not_owner") },
    })
}

pub(crate) fn wake_status(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Value {
    let surface = params
        .get("surface")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let cfg = wake_config(profile_root);
    let requirements = wake_requirements(profile_root, backend);
    let owned_by_caller = state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id);
    let listening = owned_by_caller && state.wake_listening;
    let capture = if owned_by_caller && listening && !state.wake_capture.is_empty() {
        state.wake_capture.clone()
    } else {
        wake_capture_mode(&cfg, params, &surface, &requirements)
    };
    let configured_surface = wake_surface(&cfg);
    let input_device = json!({
        "selector": cfg.get("input_device").cloned().unwrap_or(Value::Null),
        "name": null,
        "error": null,
        "max_input_channels": null,
        "default_samplerate": null,
        "hostapi_index": null,
        "hostapi": null,
    });
    json!({
        "listening": listening,
        "owned_by_caller": owned_by_caller,
        "owner_surface": state.wake_owner.as_ref().map(|owner| owner.surface.clone()),
        "phrase": wake_phrase(&cfg, &requirements),
        "provider": requirements.provider,
        "configured_surface": configured_surface,
        "input_device": input_device,
        "available": requirements.available,
        "hint": requirements.hint,
        "enabled": wake_enabled(&cfg),
        "audio_silent": false,
        "capture": capture,
        "local_input_available": requirements.local_input_available,
        "sample_rate": WAKE_SAMPLE_RATE,
        "frame_length": WAKE_FRAME_LENGTH,
    })
}

pub(crate) fn wake_feed(
    params: &Map<String, Value>,
    state: &VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Result<Value, RpcError> {
    let raw = params
        .get("pcm")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            params
                .get("pcm_b64")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .ok_or_else(|| RpcError::new(4001, "wake.feed requires base64 pcm"))?;
    let cleaned: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    let pcm = BASE64
        .decode(cleaned.as_bytes())
        .map_err(|error| RpcError::new(4001, format!("invalid base64 pcm: {error}")))?;
    if pcm.is_empty() {
        return Ok(json!({"fed": false, "reason": "empty"}));
    }
    if pcm.len() > WAKE_MAX_PCM_BYTES {
        return Err(RpcError::new(4001, "pcm frame too large"));
    }
    if let Some(rate) = params.get("sample_rate").filter(|value| !value.is_null()) {
        let rate = rate
            .as_i64()
            .or_else(|| {
                rate.as_str()
                    .and_then(|text| text.trim().parse::<i64>().ok())
            })
            .unwrap_or(-1);
        if rate != 0 && rate != WAKE_SAMPLE_RATE {
            return Err(RpcError::new(4001, "wake.feed only accepts 16 kHz PCM"));
        }
    }
    let owner_caller = state
        .wake_owner
        .as_ref()
        .is_some_and(|owner| owner.peer == peer_id);
    if !owner_caller || !state.wake_listening {
        return Ok(json!({"fed": false, "reason": "not_owner"}));
    }
    let fallback = default_backend();
    let fed = backend.unwrap_or(&fallback).feed_pcm(&pcm);
    if fed {
        Ok(json!({"fed": true, "reason": Value::Null}))
    } else {
        Ok(json!({"fed": false, "reason": "not_owner"}))
    }
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    state: &mut VoiceRuntimeState,
    backend: Option<&dyn VoiceBackend>,
    peer_id: Option<u64>,
) -> Result<Value, RpcError> {
    match method {
        "voice.toggle" => toggle(profile_root, params, state, backend),
        "voice.record" => record(profile_root, params, state, backend, peer_id),
        "voice.tts" => tts(params, backend),
        "wake.start" => wake_start(profile_root, params, state, backend, peer_id),
        "wake.stop" => Ok(wake_stop(profile_root, params, state, backend, peer_id)),
        "wake.pause" => Ok(wake_pause(state, peer_id)),
        "wake.resume" => Ok(wake_resume(state, peer_id)),
        "wake.status" => Ok(wake_status(profile_root, params, state, backend, peer_id)),
        "wake.feed" => wake_feed(params, state, backend, peer_id),
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}
