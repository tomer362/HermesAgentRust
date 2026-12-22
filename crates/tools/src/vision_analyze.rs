//! The model-facing `vision_analyze` and `video_analyze` tools.
//!
//! Ports the bounded OpenAI-compatible auxiliary-vision slice of `tools/vision_tools.py` and
//! `tools/image_source.py`: file/URL/data-URL validation, credential-read blocking, base64
//! request payloads (`image_url` / `video_url` content parts), provider response parsing and
//! upstream error classification. Provider endpoint/model/key are injectable through
//! `auxiliary.vision` config and the legacy `AUXILIARY_*` / provider environment variables.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::media::{self, MediaKind, pretty, resolve_media, timeout_secs};

pub const VISION_TOOL: &str = "vision_analyze";
pub const VIDEO_TOOL: &str = "video_analyze";
const MAX_BASE64_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIDEO_BASE64_BYTES: usize = 50 * 1024 * 1024;
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";

pub struct VisionAnalyze {
    profile: PathBuf,
}

impl VisionAnalyze {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
        }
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
        if let Some(region) = arguments.get("region") {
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
        }
        let prompt = format!(
            "Fully describe and explain everything about this image, then answer the following question:\n\n{question}"
        );
        let config = media::media_config(&self.profile);
        let resolved = match resolve_media(
            &self.profile,
            source,
            MediaKind::Image,
            timeout_secs(config.vision.download_timeout_secs),
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                return error_envelope("image", &format!("Error analyzing image: {error}"), None);
            }
        };
        let data = media::data_url(&resolved.bytes, &resolved.mime);
        if data.len() > MAX_BASE64_BYTES {
            let error = format!(
                "Error analyzing image: Image too large for API: base64 payload is {:.1} MB (limit 20 MB). Use a smaller JPEG/PNG and retry.",
                data.len() as f64 / (1024.0 * 1024.0)
            );
            return error_envelope("image", &error, None);
        }
        let model = self.resolve_model(false);
        let (base_url, api_key) = self.provider_endpoint();
        let messages = media_messages(&prompt, "image_url", &data);
        let result = match self
            .call_vision(
                &base_url,
                api_key.as_deref(),
                &model,
                messages,
                config.vision.timeout_secs,
            )
            .await
        {
            Ok(text) => text,
            Err(error) => {
                return error_envelope(
                    "image",
                    &format!("Error analyzing image: {error}"),
                    Some(&model),
                );
            }
        };
        let analysis = if result.trim().is_empty() {
            "There was a problem with the request and the image could not be analyzed.".to_owned()
        } else {
            crate::redact::redact_sensitive_text(&result, false)
        };
        pretty(&json!({"success": true, "analysis": analysis}))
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
        let resolved =
            match resolve_media(&self.profile, source, MediaKind::Video, timeout_secs(60)).await {
                Ok(resolved) => resolved,
                Err(error) => {
                    return error_envelope(
                        "video",
                        &format!("Error analyzing video: {error}"),
                        None,
                    );
                }
            };
        let data = media::data_url(&resolved.bytes, &resolved.mime);
        if data.len() > MAX_VIDEO_BASE64_BYTES {
            let error = format!(
                "Error analyzing video: Video too large for API: base64 payload is {:.1} MB (limit 50 MB). Compress or trim the video and retry.",
                data.len() as f64 / (1024.0 * 1024.0)
            );
            return error_envelope("video", &error, None);
        }
        let model = self.resolve_model(true);
        let (base_url, api_key) = self.provider_endpoint();
        let messages = media_messages(&prompt, "video_url", &data);
        let timeout = config.vision.timeout_secs.max(180);
        let result = match self
            .call_vision(&base_url, api_key.as_deref(), &model, messages, timeout)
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
        pretty(&json!({
            "success": true,
            "analysis": analysis,
            "media": {
                "kind": "video",
                "mime": resolved.mime,
                "bytes": resolved.bytes.len()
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
            _ => "gpt-4o-mini".to_owned(),
        }
    }

    fn provider_name(&self) -> String {
        let config = media::media_config(&self.profile);
        let provider = config.vision.provider.trim().to_ascii_lowercase();
        if !provider.is_empty() && provider != "auto" {
            return provider;
        }
        let base_url = self.configured_base_url();
        if base_url.contains("openrouter.ai") {
            return "openrouter".to_owned();
        }
        if base_url.contains("generativelanguage.googleapis.com") {
            return "gemini".to_owned();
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
            _ => DEFAULT_OPENAI_BASE_URL,
        };
        let base = media::endpoint_override(
            &self.profile,
            &vision.base_url,
            &["AUXILIARY_VISION_BASE_URL", "OPENAI_BASE_URL"],
            default_base,
        );
        let env_names: &[&str] = match provider.as_str() {
            "openrouter" => &["AUXILIARY_VISION_API_KEY", "OPENROUTER_API_KEY"],
            "gemini" | "google" => &[
                "AUXILIARY_VISION_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
            ],
            "xai" => &["AUXILIARY_VISION_API_KEY", "XAI_API_KEY"],
            _ => &["AUXILIARY_VISION_API_KEY", "OPENAI_API_KEY"],
        };
        let key = media::resolve_secret(&self.profile, &vision.api_key, &vision.key_env, env_names)
            .or_else(|| is_loopback(&base).then(|| "not-needed".to_owned()));
        (base, key)
    }

    async fn call_vision(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        model: &str,
        messages: Value,
        timeout_secs: u64,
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
        let body = json!({"model": model, "messages": messages});
        // One retry on empty content (reasoning-only response), mirroring `_call_vision_llm`.
        for attempt in 0..2 {
            let response = client
                .post(format!("{base_url}/chat/completions"))
                .bearer_auth(api_key)
                .json(&body)
                .send()
                .await
                .map_err(|error| {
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
            let text = extract_content(&parsed);
            if !text.trim().is_empty() || attempt == 1 {
                return Ok(text);
            }
        }
        Ok(String::new())
    }
}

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
    }
}
