//! The model-facing `vision_analyze` and `video_analyze` tools.
//!
//! Ports the bounded multimodal slice of `tools/vision_tools.py`,
//! `tools/vision_tools_image_prep.py` and `tools/image_source.py`: file/URL/data-URL
//! validation, credential-read blocking, region crop + downscale disclosure, base64 request
//! payloads (`image_url` / `video_url` content parts), native Anthropic Messages and Gemini
//! `generateContent` request shapes, video container metadata parsing and optional frame
//! extraction through an injectable command seam. Provider endpoint/model/key are injectable
//! through `auxiliary.vision` config and the legacy `AUXILIARY_*` / provider environment
//! variables.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use crate::command_runner::{CommandRunner, ProcessCommandRunner};
use crate::image_codec::{self, CropOffset, ScaleInfo};
use crate::media::{self, MediaKind, pretty, timeout_secs};
use crate::video_probe::{self, MAX_EXTRACTED_FRAMES};
use crate::vision_history::{self, VisionHistoryBudget};

pub const VISION_TOOL: &str = "vision_analyze";
pub const VIDEO_TOOL: &str = "video_analyze";
const MAX_BASE64_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIDEO_BASE64_BYTES: usize = 50 * 1024 * 1024;
const RESIZE_TARGET_BYTES: usize = 5 * 1024 * 1024;
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Clone, Debug)]
struct MediaPart {
    mime: String,
    base64: String,
}

/// Injectable image-format conversion seam for codecs the built-in pure-Rust PNG/BMP codec
/// cannot decode (JPEG, WebP, HEIC, AVIF, TIFF, SVG, interlaced PNG). Implementations rasterize
/// the input into PNG bytes so region crop, downscale and embed budgeting run on the converted
/// image; the default leaves the original bytes untouched.
#[async_trait]
pub trait VisionImageConverter: Send + Sync {
    async fn to_png(
        &self,
        _profile: &Path,
        _bytes: &[u8],
        _mime: &str,
    ) -> Result<(Vec<u8>, String), String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoVisionImageConverter;

#[async_trait]
impl VisionImageConverter for NoVisionImageConverter {
    async fn to_png(
        &self,
        _profile: &Path,
        _bytes: &[u8],
        mime: &str,
    ) -> Result<(Vec<u8>, String), String> {
        Err(format!("no image converter configured for {mime}"))
    }
}

#[derive(Clone, Debug)]
struct VisionPayload {
    prompt: String,
    parts: Vec<MediaPart>,
    video_url_part: bool,
}

#[derive(Clone)]
pub struct VisionAnalyze {
    profile: PathBuf,
    command_runner: Arc<dyn CommandRunner>,
    session_id: Option<String>,
    sleeper: Arc<dyn media::MediaSleeper>,
    history_budget: Arc<dyn VisionHistoryBudget>,
    image_converter: Arc<dyn VisionImageConverter>,
    native_attach: Option<bool>,
    native_turn_images: Vec<String>,
    delegated_child: Option<bool>,
}

impl VisionAnalyze {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            command_runner: Arc::new(ProcessCommandRunner),
            session_id: None,
            sleeper: Arc::new(media::TokioSleeper),
            history_budget: Arc::new(vision_history::GlobalVisionHistory),
            image_converter: Arc::new(NoVisionImageConverter),
            native_attach: None,
            native_turn_images: Vec::new(),
            delegated_child: None,
        }
    }

    pub fn with_command_runner(&self, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            profile: self.profile.clone(),
            command_runner: runner,
            session_id: self.session_id.clone(),
            sleeper: Arc::clone(&self.sleeper),
            history_budget: Arc::clone(&self.history_budget),
            image_converter: Arc::clone(&self.image_converter),
            native_attach: self.native_attach,
            native_turn_images: self.native_turn_images.clone(),
            delegated_child: self.delegated_child,
        }
    }

    /// Inject the media download retry sleeper (deterministic tests avoid real backoff sleeps).
    pub fn with_sleeper(&self, sleeper: Arc<dyn media::MediaSleeper>) -> Self {
        Self {
            profile: self.profile.clone(),
            command_runner: Arc::clone(&self.command_runner),
            session_id: self.session_id.clone(),
            sleeper,
            history_budget: Arc::clone(&self.history_budget),
            image_converter: Arc::clone(&self.image_converter),
            native_attach: self.native_attach,
            native_turn_images: self.native_turn_images.clone(),
            delegated_child: self.delegated_child,
        }
    }

    /// Inject the image-format converter seam (JPEG/WebP/HEIC/AVIF crop/downscale support).
    pub fn with_image_converter(mut self, converter: Arc<dyn VisionImageConverter>) -> Self {
        self.image_converter = converter;
        self
    }

    async fn convert_for_codec(&self, bytes: &mut Vec<u8>, mime: &mut String) {
        if image_codec::decode_image(bytes).is_ok() {
            return;
        }
        if let Ok((converted, converted_mime)) = self
            .image_converter
            .to_png(&self.profile, bytes, mime)
            .await
            && !converted.is_empty()
            && image_codec::decode_image(&converted).is_ok()
        {
            *bytes = converted;
            *mime = {
                let candidate = converted_mime.trim().to_ascii_lowercase();
                if candidate.is_empty() {
                    "image/png".to_owned()
                } else {
                    candidate
                }
            };
        }
    }

    /// Bind the asking session so vision calls record auxiliary usage under `vision`.
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// Inject the per-session vision embed budget store (fresh state for deterministic tests).
    pub fn with_history_budget(mut self, budget: Arc<dyn VisionHistoryBudget>) -> Self {
        self.history_budget = budget;
        self
    }

    /// Force the native multimodal tool-result attach fast path on/off instead of config routing.
    pub fn with_native_attach(mut self, native_attach: bool) -> Self {
        self.native_attach = Some(native_attach);
        self
    }

    /// Images already attached natively to the active user turn (duplicate-refusal scope).
    pub fn with_native_turn_images(mut self, images: Vec<String>) -> Self {
        self.native_turn_images = images;
        self
    }

    /// Override delegated-subagent detection (default: `HERMES_DELEGATED_CHILD_CONTEXT` env).
    pub fn with_delegated_child(mut self, delegated: bool) -> Self {
        self.delegated_child = Some(delegated);
        self
    }

    fn download_timeout(&self, configured_secs: u64) -> Duration {
        if let Some(raw) = media::profile_env(&self.profile, "HERMES_VISION_DOWNLOAD_TIMEOUT")
            && let Ok(seconds) = raw.parse::<f64>()
            && seconds.is_finite()
            && seconds > 0.0
        {
            return Duration::from_secs_f64(seconds);
        }
        timeout_secs(configured_secs)
    }

    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile);
        let vision = &config.vision;
        vision.provider != "auto"
            || !vision.model.is_empty()
            || !vision.base_url.is_empty()
            || !vision.api_key.is_empty()
            || !vision.key_env.is_empty()
            || [
                "AUXILIARY_VISION_MODEL",
                "AUXILIARY_VISION_BASE_URL",
                "AUXILIARY_VISION_API_KEY",
                "AUXILIARY_VIDEO_MODEL",
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "OPENROUTER_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "ANTHROPIC_API_KEY",
                "XAI_API_KEY",
            ]
            .iter()
            .any(|name| media::profile_env(profile, name).is_some())
    }

    pub fn vision_definition() -> Value {
        json!({
            "name": VISION_TOOL,
            "description": "Load an image into the conversation so you can see it. Call it any time the user references an image — then answer from what you see.",
            "parameters": {
                "type": "object",
                "properties": {
                    "image_url": {
                        "type": "string",
                        "description": "Image URL (http/https), local file path, or data: URL to load."
                    },
                    "question": {
                        "type": "string",
                        "description": "Your question or request about the image."
                    },
                    "region": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional [x1, y1, x2, y2] crop in ORIGINAL-image pixel coordinates, applied before any downscaling — the crop keeps full resolution. Load the full image first, then re-call with a region to zoom into small text or fine detail."
                    }
                },
                "required": ["image_url", "question"]
            }
        })
    }

    pub fn video_definition() -> Value {
        json!({
            "name": VIDEO_TOOL,
            "description": "Analyze a video from a URL or local file path using a multimodal AI model. Sends the video to a video-capable model (e.g. Gemini) for understanding. Use this for video files — for images, use vision_analyze instead. Supports mp4, webm, mov, avi, mkv, mpeg formats. Note: large videos (>20 MB) may be slow; max ~50 MB.",
            "parameters": {
                "type": "object",
                "properties": {
                    "video_url": {
                        "type": "string",
                        "description": "Video URL (http/https) or local file path to analyze."
                    },
                    "question": {
                        "type": "string",
                        "description": "Your specific question about the video. The AI will describe what happens in the video and answer your question."
                    },
                    "frame_count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_EXTRACTED_FRAMES,
                        "description": "Optional: extract this many evenly-spaced PNG frames via ffmpeg and analyze the frames as images instead of sending the video container."
                    }
                },
                "required": ["video_url", "question"]
            }
        })
    }

    pub async fn invoke_vision(&self, arguments: &Value) -> String {
        let source = arguments
            .get("image_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let question = arguments
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("");
        let region_values: Option<[i64; 4]> = match arguments.get("region") {
            None | Some(Value::Null) => None,
            Some(region) => {
                let valid = region.as_array().is_some_and(|items| {
                    items.len() == 4
                        && items.iter().all(Value::is_i64)
                        && items[0].as_i64().unwrap() < items[2].as_i64().unwrap()
                        && items[1].as_i64().unwrap() < items[3].as_i64().unwrap()
                });
                if !valid {
                    let error = "Error analyzing image: region must be [x1, y1, x2, y2] with x1 < x2 and y1 < y2";
                    return error_envelope("image", error, None);
                }
                let items = region.as_array().unwrap();
                Some([
                    items[0].as_i64().unwrap(),
                    items[1].as_i64().unwrap(),
                    items[2].as_i64().unwrap(),
                    items[3].as_i64().unwrap(),
                ])
            }
        };
        if self.native_attach_enabled() {
            return self
                .invoke_vision_native(source, question, region_values)
                .await;
        }
        let prompt = format!(
            "Fully describe and explain everything about this image, then answer the following question:\n\n{question}"
        );
        let config = media::media_config(&self.profile);
        let resolved = match media::resolve_media_with_sleeper(
            &self.profile,
            source,
            MediaKind::Image,
            self.download_timeout(config.vision.download_timeout_secs),
            self.sleeper.as_ref(),
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                return error_envelope("image", &format!("Error analyzing image: {error}"), None);
            }
        };
        let mut bytes = resolved.bytes;
        let mut mime = resolved.mime;
        self.convert_for_codec(&mut bytes, &mut mime).await;
        match mime.as_str() {
            "image/bmp" | "image/x-icon" => {
                if let Ok((image, _)) = image_codec::decode_image(&bytes)
                    && let Ok(png) = image_codec::encode_png(&image)
                {
                    bytes = png;
                    mime = "image/png".to_owned();
                }
            }
            "image/heic" | "image/avif" | "image/tiff" | "image/svg+xml" => {
                return error_envelope(
                    "image",
                    &format!(
                        "Error analyzing image: {}",
                        unsupported_image_format_guidance(&mime)
                    ),
                    None,
                );
            }
            _ => {}
        }
        let mut crop_offset: Option<CropOffset> = None;
        if let Some([x1, y1, x2, y2]) = region_values {
            let (image, _) = match image_codec::decode_image(&bytes) {
                Ok(image) => image,
                Err(_) => {
                    return error_envelope(
                        "image",
                        "Error analyzing image: region cropping requires a decodable PNG or BMP image in this port; convert the image to PNG and retry, or omit the region parameter.",
                        None,
                    );
                }
            };
            let clamped_x = x1.clamp(0, image.width() as i64) as u32;
            let clamped_y = y1.clamp(0, image.height() as i64) as u32;
            let clamped_x2 = x2.clamp(0, image.width() as i64) as u32;
            let clamped_y2 = y2.clamp(0, image.height() as i64) as u32;
            let cropped = match image.crop(x1, y1, x2, y2) {
                Ok(cropped) => cropped,
                Err(error) => {
                    return error_envelope(
                        "image",
                        &format!("Error analyzing image: {error}"),
                        None,
                    );
                }
            };
            bytes = match image_codec::encode_png(&cropped) {
                Ok(encoded) => encoded,
                Err(error) => {
                    return error_envelope(
                        "image",
                        &format!("Error analyzing image: Failed to crop region: {error}"),
                        None,
                    );
                }
            };
            mime = "image/png".to_owned();
            crop_offset = Some(CropOffset {
                x: clamped_x,
                y: clamped_y,
                width: clamped_x2.saturating_sub(clamped_x),
                height: clamped_y2.saturating_sub(clamped_y),
            });
        }
        let mut scale_info: Option<ScaleInfo> = None;
        let mut data = media::data_url(&bytes, &mime);
        if data.len() > MAX_BASE64_BYTES
            && let Ok((resized, resized_mime, scale)) =
                image_codec::resize_for_vision(&bytes, &mime, MAX_BASE64_BYTES, None)
        {
            bytes = resized;
            mime = resized_mime;
            scale_info = scale;
            data = media::data_url(&bytes, &mime);
        }
        if data.len() > MAX_BASE64_BYTES {
            let error = format!(
                "Error analyzing image: Image too large for API: base64 payload is {:.1} MB (limit 20 MB). Use a smaller JPEG/PNG and retry.",
                data.len() as f64 / (1024.0 * 1024.0)
            );
            return error_envelope("image", &error, None);
        }
        let model = self.resolve_model(false);
        let provider = self.provider_name();
        let (base_url, api_key) = self.provider_endpoint();
        let encoded = BASE64.encode(&bytes);
        let part = MediaPart {
            mime: mime.clone(),
            base64: encoded,
        };
        let mut payload = VisionPayload {
            prompt: prompt.clone(),
            parts: vec![part],
            video_url_part: false,
        };
        let mut result = self
            .call_vision(
                &provider,
                &base_url,
                api_key.as_deref(),
                &model,
                &payload,
                config.vision.timeout_secs,
                false,
            )
            .await;
        if let Err(error) = &result
            && is_image_size_error(error)
            && data.len() > RESIZE_TARGET_BYTES
            && let Ok((resized, resized_mime, scale)) =
                image_codec::resize_for_vision(&bytes, &mime, RESIZE_TARGET_BYTES, None)
        {
            bytes = resized;
            mime = resized_mime;
            scale_info = scale;
            payload.parts = vec![MediaPart {
                mime: mime.clone(),
                base64: BASE64.encode(&bytes),
            }];
            result = self
                .call_vision(
                    &provider,
                    &base_url,
                    api_key.as_deref(),
                    &model,
                    &payload,
                    config.vision.timeout_secs,
                    false,
                )
                .await;
        }
        let result = match result {
            Ok(text) => text,
            Err(error) => {
                return error_envelope(
                    "image",
                    &format!("Error analyzing image: {error}"),
                    Some(&model),
                );
            }
        };
        let scale_note = image_codec::build_scale_note(scale_info.as_ref(), crop_offset.as_ref());
        let analysis = if result.trim().is_empty() {
            "There was a problem with the request and the image could not be analyzed.".to_owned()
        } else {
            crate::redact::redact_sensitive_text(&result, false)
        };
        let analysis = match &scale_note {
            Some(note) => format!("[{note}] {analysis}"),
            None => analysis,
        };
        let mut envelope = json!({"success": true, "analysis": analysis});
        if let Some(note) = scale_note {
            envelope["scale_note"] = json!(note);
        }
        pretty(&envelope)
    }

    pub async fn invoke_video(&self, arguments: &Value) -> String {
        let source = arguments
            .get("video_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let question = arguments
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prompt = format!(
            "Fully describe and explain everything happening in this video, including visual content, motion, audio cues, text overlays, and scene transitions. Then answer the following question:\n\n{question}"
        );
        let config = media::media_config(&self.profile);
        let resolved = match media::resolve_media_with_sleeper(
            &self.profile,
            source,
            MediaKind::Video,
            self.download_timeout(60),
            self.sleeper.as_ref(),
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                return error_envelope("video", &format!("Error analyzing video: {error}"), None);
            }
        };
        let metadata = video_probe::parse_video_metadata(&resolved.bytes);
        let frame_count = match arguments.get("frame_count") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(count) if (1..=MAX_EXTRACTED_FRAMES as u64).contains(&count) => {
                    Some(count as usize)
                }
                _ => {
                    return error_envelope(
                        "video",
                        &format!(
                            "Error analyzing video: frame_count must be between 1 and {MAX_EXTRACTED_FRAMES}"
                        ),
                        None,
                    );
                }
            },
        };
        let model = self.resolve_model(true);
        let provider = self.provider_name();
        let (base_url, api_key) = self.provider_endpoint();
        let timeout = config.vision.timeout_secs.max(180);
        let mut frame_count_result = None;
        let payload = if let Some(count) = frame_count {
            let cache_dir = self.profile.join("cache/vision");
            if let Err(error) = std::fs::create_dir_all(&cache_dir) {
                return error_envelope(
                    "video",
                    &format!("Error analyzing video: could not prepare frame cache: {error}"),
                    None,
                );
            }
            let temp = match tempfile::Builder::new()
                .prefix("hermes-video-")
                .tempdir_in(&cache_dir)
            {
                Ok(temp) => temp,
                Err(error) => {
                    return error_envelope(
                        "video",
                        &format!("Error analyzing video: could not create frame tempdir: {error}"),
                        None,
                    );
                }
            };
            let extension = if resolved.mime.contains("webm") {
                "webm"
            } else {
                "mp4"
            };
            let input_path = temp.path().join(format!("input.{extension}"));
            if let Err(error) = std::fs::write(&input_path, &resolved.bytes) {
                return error_envelope(
                    "video",
                    &format!("Error analyzing video: could not stage video bytes: {error}"),
                    None,
                );
            }
            let frame_dir = temp.path().join("frames");
            let frames = match video_probe::extract_frames_with_runner(
                self.command_runner.as_ref(),
                &self.profile,
                &input_path,
                metadata.duration_seconds,
                count,
                &frame_dir,
            )
            .await
            {
                Ok(frames) => frames,
                Err(error) => {
                    return error_envelope(
                        "video",
                        &format!("Error analyzing video: {error}"),
                        None,
                    );
                }
            };
            let mut parts = Vec::new();
            for frame in &frames {
                let bytes = match std::fs::read(frame) {
                    Ok(bytes) if !bytes.is_empty() => bytes,
                    _ => {
                        return error_envelope(
                            "video",
                            "Error analyzing video: extracted frame was empty",
                            None,
                        );
                    }
                };
                let mime = media::sniff_image_mime(&bytes)
                    .unwrap_or("image/png")
                    .to_owned();
                parts.push(MediaPart {
                    mime,
                    base64: BASE64.encode(bytes),
                });
            }
            frame_count_result = Some(parts.len());
            VisionPayload {
                prompt: prompt.clone(),
                parts,
                video_url_part: false,
            }
        } else {
            let data = media::data_url(&resolved.bytes, &resolved.mime);
            if data.len() > MAX_VIDEO_BASE64_BYTES {
                let error = format!(
                    "Error analyzing video: Video too large for API: base64 payload is {:.1} MB (limit 50 MB). Compress or trim the video and retry.",
                    data.len() as f64 / (1024.0 * 1024.0)
                );
                return error_envelope("video", &error, None);
            }
            VisionPayload {
                prompt: prompt.clone(),
                parts: vec![MediaPart {
                    mime: resolved.mime.clone(),
                    base64: BASE64.encode(&resolved.bytes),
                }],
                video_url_part: true,
            }
        };
        let result = match self
            .call_vision(
                &provider,
                &base_url,
                api_key.as_deref(),
                &model,
                &payload,
                timeout,
                frame_count_result.is_none(),
            )
            .await
        {
            Ok(text) => text,
            Err(error) => {
                return error_envelope(
                    "video",
                    &format!("Error analyzing video: {error}"),
                    Some(&model),
                );
            }
        };
        let analysis = if result.trim().is_empty() {
            "There was a problem with the request and the video could not be analyzed.".to_owned()
        } else {
            crate::redact::redact_sensitive_text(&result, false)
        };
        let mut media_info = json!({
            "kind": "video",
            "mime": resolved.mime,
            "bytes": resolved.bytes.len()
        });
        if metadata != Default::default() {
            media_info["metadata"] = metadata.to_json();
        }
        if let Some(frames) = frame_count_result {
            media_info["frames"] = json!(frames);
        }
        pretty(&json!({
            "success": true,
            "analysis": analysis,
            "media": media_info
        }))
    }

    fn native_attach_enabled(&self) -> bool {
        if let Some(value) = self.native_attach {
            return value;
        }
        let source = media::config_source(&self.profile);
        let policy = match hermes_config::media::image_input_policy(&source) {
            Ok(policy) => policy,
            Err(_) => return false,
        };
        match policy.mode.as_str() {
            "native" => true,
            "text" => false,
            _ => {
                let config = media::media_config(&self.profile);
                let vision = &config.vision;
                let explicit_aux = !matches!(
                    vision.provider.trim().to_ascii_lowercase().as_str(),
                    "" | "auto"
                ) || !vision.model.trim().is_empty()
                    || !vision.base_url.trim().is_empty();
                if explicit_aux {
                    return false;
                }
                let (Some(provider), Some(model)) = (policy.main_provider, policy.main_model)
                else {
                    return false;
                };
                if !hermes_providers::provider_data::supports_vision_tool_messages(&provider) {
                    return false;
                }
                hermes_providers::capabilities::model_capabilities(&provider, &model)
                    .and_then(|capabilities| capabilities.supports_vision)
                    == Some(true)
            }
        }
    }

    fn delegated_child(&self) -> bool {
        if let Some(value) = self.delegated_child {
            return value;
        }
        [
            "HERMES_DELEGATED_CHILD_CONTEXT",
            "HERMES_DELEGATED_CHILD_PROCESS_CONTEXT",
        ]
        .iter()
        .any(|name| {
            media::profile_env(&self.profile, name).is_some_and(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "false" | "no" | "off"
                )
            })
        })
    }

    async fn invoke_vision_native(
        &self,
        source: &str,
        question: &str,
        region_values: Option<[i64; 4]>,
    ) -> String {
        if source.trim().is_empty() {
            return media::tool_error("image_url is required", Some(false));
        }
        if let Some(duplicate) = vision_history::native_turn_duplicate(
            source,
            region_values.as_ref(),
            &self.native_turn_images,
        ) {
            return duplicate;
        }
        let config = media::media_config(&self.profile);
        let session = self
            .session_id
            .clone()
            .or_else(|| media::profile_env(&self.profile, "HERMES_SESSION_ID"))
            .unwrap_or_default();
        let cap = vision_history::resolve_repeat_cap(
            config.vision_section.max_calls_per_image,
            self.delegated_child(),
        );
        let mut reserved = false;
        if cap > 0 {
            match self.history_budget.reserve(&session, source, cap) {
                Ok(()) => reserved = true,
                Err(count) => return vision_history::repeat_refusal_json(count, cap),
            }
        }
        match self
            .prepare_native_vision(source, question, region_values, &config)
            .await
        {
            Ok(envelope) => {
                if !reserved {
                    self.history_budget.record(&session, source);
                }
                pretty(&envelope)
            }
            Err(error) => {
                if reserved {
                    self.history_budget.release(&session, source);
                }
                media::tool_error(&error, Some(false))
            }
        }
    }

    async fn prepare_native_vision(
        &self,
        source: &str,
        question: &str,
        region_values: Option<[i64; 4]>,
        config: &hermes_config::media::MediaConfig,
    ) -> Result<Value, String> {
        let resolved = media::resolve_media_with_sleeper(
            &self.profile,
            source,
            MediaKind::Image,
            self.download_timeout(config.vision.download_timeout_secs),
            self.sleeper.as_ref(),
        )
        .await?;
        let original_size = resolved.bytes.len();
        let mut bytes = resolved.bytes;
        let mut mime = resolved.mime;
        self.convert_for_codec(&mut bytes, &mut mime).await;
        match mime.as_str() {
            "image/bmp" | "image/x-icon" => {
                if let Ok((image, _)) = image_codec::decode_image(&bytes)
                    && let Ok(png) = image_codec::encode_png(&image)
                {
                    bytes = png;
                    mime = "image/png".to_owned();
                }
            }
            "image/heic" | "image/avif" | "image/tiff" | "image/svg+xml" => {
                return Err(unsupported_image_format_guidance(&mime));
            }
            _ => {}
        }
        let mut crop_offset: Option<CropOffset> = None;
        if let Some([x1, y1, x2, y2]) = region_values {
            let (image, _) = image_codec::decode_image(&bytes).map_err(|_| {
                "region cropping requires a decodable PNG or BMP image in this port; convert the image to PNG and retry, or omit the region parameter.".to_owned()
            })?;
            let clamped_x = x1.clamp(0, image.width() as i64) as u32;
            let clamped_y = y1.clamp(0, image.height() as i64) as u32;
            let clamped_x2 = x2.clamp(0, image.width() as i64) as u32;
            let clamped_y2 = y2.clamp(0, image.height() as i64) as u32;
            let cropped = image
                .crop(x1, y1, x2, y2)
                .map_err(|error| format!("Error analyzing image: {error}"))?;
            bytes = image_codec::encode_png(&cropped)
                .map_err(|error| format!("Failed to crop region: {error}"))?;
            mime = "image/png".to_owned();
            crop_offset = Some(CropOffset {
                x: clamped_x,
                y: clamped_y,
                width: clamped_x2.saturating_sub(clamped_x),
                height: clamped_y2.saturating_sub(clamped_y),
            });
        }
        let mut scale_info: Option<ScaleInfo> = None;
        let mut data = media::data_url(&bytes, &mime);
        let embed_target =
            vision_history::resolve_embed_target_bytes(config.vision_section.embed_target_bytes);
        let over_dims = image_codec::decode_image(&bytes).is_ok_and(|(image, _)| {
            image.width().max(image.height()) > vision_history::EMBED_MAX_DIMENSION
        });
        if (data.len() > embed_target || over_dims)
            && let Ok((resized, resized_mime, scale)) = image_codec::resize_for_vision(
                &bytes,
                &mime,
                embed_target,
                Some(vision_history::EMBED_MAX_DIMENSION),
            )
            && scale.is_some()
        {
            bytes = resized;
            mime = resized_mime;
            scale_info = scale;
            data = media::data_url(&bytes, &mime);
        }
        if data.len() > MAX_BASE64_BYTES {
            return Err(format!(
                "Image too large for vision API: base64 payload is {:.1} MB (limit 20 MB) even after resizing. Run `hermes pm repair` to restore Pillow for auto-resize, or compress the image manually.",
                data.len() as f64 / (1024.0 * 1024.0)
            ));
        }
        let scale_note = image_codec::build_scale_note(scale_info.as_ref(), crop_offset.as_ref());
        let mut text_part = String::from(
            "Image loaded into your context — you can see it natively now. Use your built-in vision to answer the user.",
        );
        if !question.trim().is_empty() {
            text_part.push_str(&format!("\n\nQuestion: {}", question.trim()));
        }
        if let Some(note) = &scale_note {
            text_part.push_str(&format!("\n\nNote: {note}"));
        }
        let summary = format!(
            "Image attached natively for the main model ({:.1} KB). Answer using built-in vision.",
            original_size as f64 / 1024.0
        );
        let meta_url: String = source.chars().take(200).collect();
        Ok(json!({
            "_multimodal": true,
            "content": [
                {"type": "text", "text": text_part},
                {"type": "image_url", "image_url": {"url": data}}
            ],
            "text_summary": summary,
            "meta": {
                "image_url": meta_url,
                "size_bytes": original_size,
                "native_vision": true
            }
        }))
    }

    fn resolve_model(&self, video: bool) -> String {
        let config = media::media_config(&self.profile);
        let env_model = if video {
            media::profile_env(&self.profile, "AUXILIARY_VIDEO_MODEL")
                .or_else(|| media::profile_env(&self.profile, "AUXILIARY_VISION_MODEL"))
        } else {
            media::profile_env(&self.profile, "AUXILIARY_VISION_MODEL")
        };
        let configured = config.vision.model.trim();
        if !configured.is_empty() {
            return configured.to_owned();
        }
        if let Some(model) = env_model {
            return model;
        }
        let provider = self.provider_name();
        match provider.as_str() {
            "openrouter" => "google/gemini-2.0-flash-001".to_owned(),
            "gemini" | "google" => {
                if video {
                    "gemini-2.5-flash".to_owned()
                } else {
                    "gemini-2.0-flash".to_owned()
                }
            }
            "anthropic" => "claude-sonnet-4-5".to_owned(),
            _ => "gpt-4o-mini".to_owned(),
        }
    }

    fn provider_name(&self) -> String {
        let config = media::media_config(&self.profile);
        let provider = config.vision.provider.trim().to_ascii_lowercase();
        if !provider.is_empty() && provider != "auto" {
            return match provider.as_str() {
                "google" | "google-gemini" | "google-vertex-gemini" => "gemini".to_owned(),
                "claude" | "anthropic-direct" | "anthropic-vertex" => "anthropic".to_owned(),
                other => other.to_owned(),
            };
        }
        let base_url = self.configured_base_url();
        if base_url.contains("openrouter.ai") {
            return "openrouter".to_owned();
        }
        if base_url.contains("generativelanguage.googleapis.com") {
            return "gemini".to_owned();
        }
        if base_url.contains("anthropic.com") {
            return "anthropic".to_owned();
        }
        if base_url.is_empty() {
            if media::profile_env(&self.profile, "OPENROUTER_API_KEY").is_some() {
                return "openrouter".to_owned();
            }
            if media::profile_env(&self.profile, "GEMINI_API_KEY").is_some()
                || media::profile_env(&self.profile, "GOOGLE_API_KEY").is_some()
            {
                return "gemini".to_owned();
            }
            if media::profile_env(&self.profile, "ANTHROPIC_API_KEY").is_some() {
                return "anthropic".to_owned();
            }
            if media::profile_env(&self.profile, "XAI_API_KEY").is_some() {
                return "xai".to_owned();
            }
        }
        "openai".to_owned()
    }

    fn configured_base_url(&self) -> String {
        let config = media::media_config(&self.profile);
        if !config.vision.base_url.trim().is_empty() {
            return config
                .vision
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_owned();
        }
        media::profile_env(&self.profile, "AUXILIARY_VISION_BASE_URL").unwrap_or_default()
    }

    fn provider_endpoint(&self) -> (String, Option<String>) {
        let config = media::media_config(&self.profile);
        let vision = &config.vision;
        let provider = self.provider_name();
        let default_base = match provider.as_str() {
            "openrouter" => DEFAULT_OPENROUTER_BASE_URL,
            "gemini" | "google" => DEFAULT_GEMINI_BASE_URL,
            "xai" => DEFAULT_XAI_BASE_URL,
            "anthropic" => DEFAULT_ANTHROPIC_BASE_URL,
            _ => DEFAULT_OPENAI_BASE_URL,
        };
        let base_envs: &[&str] = match provider.as_str() {
            "gemini" | "google" => &[
                "AUXILIARY_VISION_BASE_URL",
                "GEMINI_BASE_URL",
                "OPENAI_BASE_URL",
            ],
            "anthropic" => &[
                "AUXILIARY_VISION_BASE_URL",
                "ANTHROPIC_BASE_URL",
                "OPENAI_BASE_URL",
            ],
            _ => &["AUXILIARY_VISION_BASE_URL", "OPENAI_BASE_URL"],
        };
        let base =
            media::endpoint_override(&self.profile, &vision.base_url, base_envs, default_base);
        let env_names: &[&str] = match provider.as_str() {
            "openrouter" => &["AUXILIARY_VISION_API_KEY", "OPENROUTER_API_KEY"],
            "gemini" | "google" => &[
                "AUXILIARY_VISION_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
            ],
            "anthropic" => &["AUXILIARY_VISION_API_KEY", "ANTHROPIC_API_KEY"],
            "xai" => &["AUXILIARY_VISION_API_KEY", "XAI_API_KEY"],
            _ => &["AUXILIARY_VISION_API_KEY", "OPENAI_API_KEY"],
        };
        let key = media::resolve_secret(&self.profile, &vision.api_key, &vision.key_env, env_names)
            .or_else(|| is_loopback(&base).then(|| "not-needed".to_owned()));
        (base, key)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_vision(
        &self,
        provider: &str,
        base_url: &str,
        api_key: Option<&str>,
        model: &str,
        payload: &VisionPayload,
        timeout_secs: u64,
        video: bool,
    ) -> Result<String, String> {
        let Some(api_key) = api_key else {
            return Err(
                "No vision API key set. Configure auxiliary.vision.api_key or OPENAI_API_KEY."
                    .to_owned(),
            );
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs.max(1)))
            .build()
            .map_err(|error| error.to_string())?;
        let base = base_url.trim_end_matches('/');
        let vision_config = media::media_config(&self.profile).vision;
        let max_tokens = vision_config.max_tokens;
        let temperature = vision_config.temperature;
        let url = match provider {
            "anthropic" => {
                if base.ends_with("/v1") {
                    format!("{base}/messages")
                } else {
                    format!("{base}/v1/messages")
                }
            }
            "gemini" | "google" => {
                format!("{}/models/{model}:generateContent", gemini_base_url(base))
            }
            _ => format!("{base}/chat/completions"),
        };
        let body = match provider {
            "anthropic" => {
                let mut content = vec![json!({"type": "text", "text": payload.prompt})];
                let media_type = if video && payload.video_url_part {
                    "video"
                } else {
                    "image"
                };
                for part in &payload.parts {
                    content.push(json!({
                        "type": media_type,
                        "source": {
                            "type": "base64",
                            "media_type": part.mime,
                            "data": part.base64
                        }
                    }));
                }
                json!({
                    "model": model,
                    "max_tokens": max_tokens.unwrap_or(4096),
                    "temperature": temperature,
                    "messages": [{"role": "user", "content": content}]
                })
            }
            "gemini" | "google" => {
                let mut parts = vec![json!({"text": payload.prompt})];
                for part in &payload.parts {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": part.mime,
                            "data": part.base64
                        }
                    }));
                }
                let mut generation = json!({"temperature": temperature});
                if let Some(cap) = max_tokens {
                    generation["maxOutputTokens"] = json!(cap);
                }
                json!({
                    "contents": [{"role": "user", "parts": parts}],
                    "generationConfig": generation
                })
            }
            _ => {
                let content = openai_content(payload);
                let mut body = json!({
                    "model": model,
                    "temperature": temperature,
                    "messages": [{"role": "user", "content": content}]
                });
                if let Some(cap) = max_tokens {
                    let param = hermes_providers::request_policy::max_tokens_param(
                        Some(provider),
                        base_url,
                        model,
                    )
                    .unwrap_or("max_tokens");
                    body[param] = json!(cap);
                }
                body
            }
        };
        // One retry on empty content (reasoning-only response), mirroring `_call_vision_llm`.
        for attempt in 0..2 {
            let mut request = client.post(&url).json(&body);
            request = match provider {
                "anthropic" => request
                    .header("x-api-key", api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION),
                "gemini" | "google" => request.header("x-goog-api-key", api_key),
                _ => request.bearer_auth(api_key),
            };
            let response = request.send().await.map_err(|error| {
                if error.is_timeout() {
                    "request timed out".to_owned()
                } else {
                    format!("{}", error.without_url())
                }
            })?;
            let status = response.status();
            let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
            if !status.is_success() {
                return Err(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ));
            }
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "vision response was not valid JSON".to_owned())?;
            self.record_usage(provider, base_url, model, &parsed).await;
            let text = match provider {
                "anthropic" => extract_anthropic_content(&parsed),
                "gemini" | "google" => extract_gemini_content(&parsed),
                _ => extract_content(&parsed),
            };
            if !text.trim().is_empty() || attempt == 1 {
                return Ok(text);
            }
        }
        Ok(String::new())
    }

    /// Best-effort auxiliary usage accounting for one vision/video call (`task='vision'`).
    async fn record_usage(&self, provider: &str, base_url: &str, model: &str, response: &Value) {
        let Some(session_id) = self
            .session_id
            .as_deref()
            .and_then(|id| id.parse::<hermes_contracts::SessionId>().ok())
        else {
            return;
        };
        let Some(usage) = vision_response_usage(provider, response) else {
            return;
        };
        let route = hermes_runtime::pricing::BillingRoute {
            provider: provider.trim().to_ascii_lowercase(),
            model: model.to_owned(),
            base_url: base_url.to_owned(),
        };
        let record = hermes_runtime::pricing::usage_record(Some(&route), usage);
        let _ = hermes_sqlite::record_auxiliary_usage(
            self.profile.clone(),
            session_id,
            "vision".to_owned(),
            record,
        )
        .await;
    }
}

fn uint(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().filter(|v| *v > 0.0).map(|v| v as u64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn nested_uint(value: &Value, path: &[&str]) -> u64 {
    let mut current = value;
    for key in path {
        let Some(next) = current.get(*key) else {
            return 0;
        };
        current = next;
    }
    uint(Some(current))
}

fn vision_cost(value: &Value) -> Option<f64> {
    let raw = value.get("usage").and_then(|usage| usage.get("cost"))?;
    let cost = match raw {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (cost.is_finite() && cost >= 0.0).then_some(cost)
}

fn vision_response_usage(provider: &str, response: &Value) -> Option<hermes_contracts::TokenUsage> {
    let provider = provider.trim().to_ascii_lowercase();
    if matches!(provider.as_str(), "gemini" | "google") {
        let usage = response.get("usageMetadata")?;
        let cached = uint(usage.get("cachedContentTokenCount"));
        let thoughts = uint(usage.get("thoughtsTokenCount"));
        let prompt = uint(usage.get("promptTokenCount"));
        let input = prompt.saturating_sub(cached);
        let output = uint(usage.get("candidatesTokenCount")).saturating_add(thoughts);
        if input == 0 && output == 0 && cached == 0 && thoughts == 0 {
            return None;
        }
        return Some(hermes_contracts::TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cached,
            reasoning_tokens: thoughts,
            ..hermes_contracts::TokenUsage::default()
        });
    }
    let usage = response.get("usage")?;
    if !usage.is_object() {
        return None;
    }
    let anthropic = provider == "anthropic";
    let (raw_input, output) = if anthropic {
        (
            uint(usage.get("input_tokens")),
            uint(usage.get("output_tokens")),
        )
    } else {
        (
            uint(
                usage
                    .get("prompt_tokens")
                    .or_else(|| usage.get("input_tokens")),
            ),
            uint(
                usage
                    .get("completion_tokens")
                    .or_else(|| usage.get("output_tokens")),
            ),
        )
    };
    let cache_read = if anthropic {
        uint(usage.get("cache_read_input_tokens"))
    } else {
        nested_uint(usage, &["prompt_tokens_details", "cached_tokens"])
            .max(uint(usage.get("cache_read_input_tokens")))
            .max(uint(usage.get("prompt_cache_hit_tokens")))
            .max(uint(usage.get("cached_tokens")))
    };
    let cache_write = if anthropic {
        uint(usage.get("cache_creation_input_tokens"))
    } else {
        nested_uint(usage, &["prompt_tokens_details", "cache_write_tokens"])
            .max(nested_uint(
                usage,
                &["prompt_tokens_details", "cache_creation_input_tokens"],
            ))
            .max(uint(usage.get("cache_creation_input_tokens")))
            .max(uint(usage.get("cache_write_tokens")))
    };
    let input = if anthropic {
        raw_input
    } else {
        raw_input.saturating_sub(cache_read.saturating_add(cache_write))
    };
    let reasoning = nested_uint(usage, &["output_tokens_details", "reasoning_tokens"])
        .max(nested_uint(
            usage,
            &["completion_tokens_details", "reasoning_tokens"],
        ))
        .max(nested_uint(
            usage,
            &["output_tokens_details", "thinking_tokens"],
        ));
    let cache_write_1h =
        nested_uint(usage, &["cache_creation", "ephemeral_1h_input_tokens"]).min(cache_write);
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 && reasoning == 0 {
        return None;
    }
    let fast_mode = usage
        .get("speed")
        .and_then(Value::as_str)
        .is_some_and(|speed| speed.trim().eq_ignore_ascii_case("fast"));
    Some(hermes_contracts::TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
        cache_write_1h_tokens: cache_write_1h,
        service_tier: usage
            .get("service_tier")
            .and_then(Value::as_str)
            .map(hermes_contracts::ServiceTier::from_wire)
            .unwrap_or_default(),
        fast_mode,
        actual_cost_usd: vision_cost(response),
    })
}

/// Mirror upstream `normalize_gemini_base_url`: ensure the native base carries a version segment
/// (`v1beta`, `v1`, ...), appending `/v1beta` to a bare host/root and stripping `/openai`.
pub(crate) fn gemini_base_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    let trimmed = if trimmed.to_ascii_lowercase().ends_with("/openai") {
        trimmed[..trimmed.len() - "/openai".len()].trim_end_matches('/')
    } else {
        trimmed
    };
    if trimmed.is_empty() {
        return DEFAULT_GEMINI_BASE_URL.to_owned();
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    let version_segment = last
        .strip_prefix('v')
        .or_else(|| last.strip_prefix('V'))
        .is_some_and(|rest| {
            let digits_end = rest
                .char_indices()
                .find(|(_, ch)| !ch.is_ascii_digit())
                .map(|(index, _)| index)
                .unwrap_or(rest.len());
            digits_end > 0 && {
                let suffix = &rest[digits_end..];
                suffix.is_empty() || suffix.starts_with("alpha") || suffix.starts_with("beta")
            }
        });
    if version_segment {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1beta")
    }
}

fn openai_content(payload: &VisionPayload) -> Value {
    let mut content = vec![json!({"type": "text", "text": payload.prompt})];
    for part in &payload.parts {
        let data_url = format!("data:{};base64,{}", part.mime, part.base64);
        if payload.video_url_part && payload.parts.len() == 1 {
            content.push(json!({"type": "video_url", "video_url": {"url": data_url}}));
        } else {
            content.push(json!({"type": "image_url", "image_url": {"url": data_url}}));
        }
    }
    Value::Array(content)
}

#[cfg(test)]
fn media_messages(prompt: &str, part_type: &str, data_url: &str) -> Value {
    json!([{
        "role": "user",
        "content": [
            {"type": "text", "text": prompt},
            {"type": part_type, part_type: {"url": data_url}}
        ]
    }])
}

fn extract_content(response: &Value) -> String {
    let Some(message) = response
        .pointer("/choices/0/message")
        .or_else(|| response.get("message"))
    else {
        return String::new();
    };
    let content = message.get("content");
    match content {
        Some(Value::String(text)) => return text.clone(),
        Some(Value::Array(parts)) => {
            let joined: String = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.as_str())
                })
                .collect::<Vec<_>>()
                .join("");
            if !joined.is_empty() {
                return joined;
            }
        }
        _ => {}
    }
    message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn extract_anthropic_content(response: &Value) -> String {
    let Some(parts) = response.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| {
            if part.get("type").and_then(Value::as_str) == Some("text") {
                part.get("text").and_then(Value::as_str)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("")
}

fn extract_gemini_content(response: &Value) -> String {
    let Some(parts) = response
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

fn is_image_size_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "too large",
        "payload",
        "413",
        "content_too_large",
        "request_too_large",
        "exceeds",
        "size limit",
        "image_url",
        "invalid_request",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

fn unsupported_image_format_guidance(mime: &str) -> String {
    match mime {
        "image/heic" => "This is a HEIC/HEIF image (common for iPhone photos), which vision models cannot read directly, and no HEIF decoder is installed in this build. Convert the image to PNG/JPEG first and retry.".to_owned(),
        "image/avif" => "This is an AVIF image, which vision models cannot read directly, and no AV1 decoder is installed in this build. Convert the image to PNG/JPEG first and retry.".to_owned(),
        "image/svg+xml" => "This is an SVG, which vision models cannot read directly, and no SVG rasterizer is installed in this build. Convert the SVG to PNG first — e.g. open it in a browser and screenshot it — then re-run vision_analyze on the PNG.".to_owned(),
        other => format!("Image format {other:?} is not supported by the vision API and could not be converted to PNG. Convert it to PNG or JPEG and try again."),
    }
}

fn error_envelope(kind: &str, error: &str, model: Option<&str>) -> String {
    let error_msg = media::bounded_redacted(error);
    let lower = error_msg.to_ascii_lowercase();
    let analysis = if [
        "402",
        "insufficient",
        "payment required",
        "credits",
        "billing",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
    {
        format!(
            "Insufficient credits or payment required. Please top up your API provider account and try again. Error: {error_msg}"
        )
    } else if kind == "image" {
        if [
            "does not support",
            "not support image",
            "content_policy",
            "multimodal",
            "unrecognized request argument",
            "image input",
        ]
        .iter()
        .any(|hint| lower.contains(hint))
        {
            format!(
                "{} does not support vision or our request was not accepted by the server. Error: {error_msg}",
                model.unwrap_or("The model")
            )
        } else if lower.contains("invalid_request") || lower.contains("image_url") {
            format!(
                "The vision API rejected the image. This can happen when the image is in an unsupported format, corrupted, or still too large after auto-resize. Try a smaller JPEG/PNG and retry. Error: {error_msg}"
            )
        } else {
            format!(
                "There was a problem with the request and the image could not be analyzed. Error: {error_msg}"
            )
        }
    } else if [
        "does not support",
        "not support video",
        "content_policy",
        "multimodal",
        "unrecognized request argument",
        "video input",
        "video_url",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
    {
        format!(
            "The model does not support video analysis or the request was rejected. Ensure you're using a video-capable model (e.g. google/gemini-2.5-flash). Error: {error_msg}"
        )
    } else if [
        "too large",
        "payload",
        "413",
        "content_too_large",
        "request_too_large",
        "exceeds",
        "size limit",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
    {
        format!(
            "The video is too large for the API. Try compressing or trimming the video (max ~50 MB). Error: {error_msg}"
        )
    } else {
        format!(
            "There was a problem with the request and the video could not be analyzed. Error: {error_msg}"
        )
    };
    pretty(&json!({
        "success": false,
        "error": error_msg,
        "analysis": media::bounded_redacted(&analysis)
    }))
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_message_shape_and_content_extraction() {
        let messages = media_messages("describe", "image_url", "data:image/png;base64,AAA");
        assert_eq!(messages[0]["content"][0]["type"], "text");
        assert_eq!(messages[0]["content"][1]["type"], "image_url");
        assert_eq!(
            messages[0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAA"
        );
        let response = json!({"choices": [{"message": {"content": "hello"}}]});
        assert_eq!(extract_content(&response), "hello");
        let response = json!({"choices": [{"message": {"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}}]});
        assert_eq!(extract_content(&response), "ab");
        let response =
            json!({"choices": [{"message": {"content": null, "reasoning_content": "thought"}}]});
        assert_eq!(extract_content(&response), "thought");
        let anthropic = json!({"content": [
            {"type": "text", "text": "a"},
            {"type": "text", "text": "b"}
        ]});
        assert_eq!(extract_anthropic_content(&anthropic), "ab");
        let gemini = json!({"candidates": [{"content": {"parts": [
            {"text": "x"}, {"text": "y"}
        ]}}]});
        assert_eq!(extract_gemini_content(&gemini), "xy");
    }

    #[test]
    fn payload_shapes_match_openai_anthropic_and_gemini_contracts() {
        let payload = VisionPayload {
            prompt: "describe".to_owned(),
            parts: vec![MediaPart {
                mime: "image/png".to_owned(),
                base64: "AAA".to_owned(),
            }],
            video_url_part: false,
        };
        let openai = openai_content(&payload);
        assert_eq!(openai[0]["type"], "text");
        assert_eq!(openai[1]["type"], "image_url");
        assert_eq!(openai[1]["image_url"]["url"], "data:image/png;base64,AAA");
        let video = VisionPayload {
            prompt: "describe".to_owned(),
            parts: vec![MediaPart {
                mime: "video/mp4".to_owned(),
                base64: "BBB".to_owned(),
            }],
            video_url_part: true,
        };
        let openai = openai_content(&video);
        assert_eq!(openai[1]["type"], "video_url");
        assert_eq!(openai[1]["video_url"]["url"], "data:video/mp4;base64,BBB");
    }

    #[test]
    fn error_classification_matches_upstream_hints() {
        let value: Value = serde_json::from_str(&error_envelope(
            "image",
            "Error analyzing image: HTTP 402 billing",
            None,
        ))
        .unwrap();
        assert_eq!(value["success"], false);
        assert!(
            value["analysis"]
                .as_str()
                .unwrap()
                .contains("Insufficient credits")
        );
        let value: Value = serde_json::from_str(&error_envelope(
            "video",
            "Error analyzing video: unsupported video format",
            None,
        ))
        .unwrap();
        assert!(value["analysis"].as_str().unwrap().contains("Error"));
        assert!(is_image_size_error(
            "Error analyzing image: HTTP 413 payload too large"
        ));
    }

    #[test]
    fn unsupported_codec_guidance_names_the_missing_decoder() {
        assert!(
            unsupported_image_format_guidance("image/heic")
                .to_lowercase()
                .contains("heic")
        );
        assert!(
            unsupported_image_format_guidance("image/avif")
                .to_lowercase()
                .contains("avif")
        );
        assert!(
            unsupported_image_format_guidance("image/svg+xml")
                .to_lowercase()
                .contains("svg")
        );
        assert!(
            unsupported_image_format_guidance("image/tiff")
                .to_lowercase()
                .contains("png or jpeg")
        );
    }

    #[test]
    fn download_timeout_env_override_is_parsed_safely() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let vision = VisionAnalyze::new(profile);
        assert_eq!(vision.download_timeout(30), Duration::from_secs(30));
        std::fs::write(profile.join(".env"), "HERMES_VISION_DOWNLOAD_TIMEOUT=0.5\n").unwrap();
        assert_eq!(vision.download_timeout(30), Duration::from_millis(500));
        std::fs::write(profile.join(".env"), "HERMES_VISION_DOWNLOAD_TIMEOUT=-3\n").unwrap();
        assert_eq!(vision.download_timeout(45), Duration::from_secs(45));
        std::fs::write(
            profile.join(".env"),
            "HERMES_VISION_DOWNLOAD_TIMEOUT=not-a-number\n",
        )
        .unwrap();
        assert_eq!(vision.download_timeout(45), Duration::from_secs(45));
    }

    #[test]
    fn definitions_match_upstream_schemas() {
        let vision = VisionAnalyze::vision_definition();
        assert_eq!(vision["name"], "vision_analyze");
        assert_eq!(
            vision["parameters"]["required"],
            json!(["image_url", "question"])
        );
        assert_eq!(vision["parameters"]["properties"]["region"]["minItems"], 4);
        let video = VisionAnalyze::video_definition();
        assert_eq!(video["name"], "video_analyze");
        assert_eq!(
            video["parameters"]["required"],
            json!(["video_url", "question"])
        );
        assert_eq!(
            video["parameters"]["properties"]["frame_count"]["maximum"],
            json!(MAX_EXTRACTED_FRAMES)
        );
    }
}
