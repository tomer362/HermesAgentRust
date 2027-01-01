//! Provider-specific xAI Grok Imagine video edit/extend tools (`xai_video_edit`,
//! `xai_video_extend`).
//!
//! Mirrors `plugins/video_gen/xai/__init__.py` at the pinned upstream commit: public HTTPS
//! `video_url` input is sent as `video.url` to `/videos/edits` or `/videos/extensions`,
//! polled through `/videos/{request_id}`, and returned with the same success/error envelope
//! as `video_generate`. Edits carry no duration field; extensions clamp the optional
//! duration to `[1, 10]` seconds (default 6).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hermes_config::media::VideoGenConfig;
use serde_json::{Value, json};

use crate::media::{self, pretty};
use crate::video_generate::{download_video_output, get_json, http_client, is_loopback, post_json};

pub const EDIT_TOOL: &str = "xai_video_edit";
pub const EXTEND_TOOL: &str = "xai_video_extend";
pub const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_XAI_MODEL: &str = "grok-imagine-video";
pub const DEFAULT_EDIT_DURATION: i64 = 8;
pub const DEFAULT_EXTEND_DURATION: i64 = 6;
const MAX_EXTEND_DURATION: i64 = 10;
const POLL_TIMEOUT: Duration = Duration::from_secs(240);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XaiVideoAction {
    Edit,
    Extend,
}

impl XaiVideoAction {
    pub fn name(self) -> &'static str {
        match self {
            Self::Edit => EDIT_TOOL,
            Self::Extend => EXTEND_TOOL,
        }
    }

    pub fn operation(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Extend => "extend",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Edit => "edits",
            Self::Extend => "extensions",
        }
    }
}

pub struct XaiVideoTool {
    profile: PathBuf,
    pub action: XaiVideoAction,
}

impl XaiVideoTool {
    pub fn new(profile: &Path, action: XaiVideoAction) -> Self {
        Self {
            profile: profile.to_owned(),
            action,
        }
    }

    fn base_url(config: &VideoGenConfig, profile: &Path) -> String {
        media::endpoint_override(
            profile,
            &config.xai.base_url,
            &["XAI_BASE_URL"],
            DEFAULT_XAI_BASE_URL,
        )
    }

    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile).video_gen;
        if !config.provider.trim().eq_ignore_ascii_case("xai") {
            return false;
        }
        let base_url = Self::base_url(&config, profile);
        media::profile_env(profile, "XAI_API_KEY").is_some() || is_loopback(&base_url)
    }

    pub fn definition(&self) -> Value {
        let (verb, noun, prompt_verb) = match self.action {
            XaiVideoAction::Edit => ("Edit", "editing", "modify"),
            XaiVideoAction::Extend => ("Extend", "extension", "continue"),
        };
        let mut properties = serde_json::Map::new();
        properties.insert(
            "prompt".to_owned(),
            json!({
                "type": "string",
                "description": format!("Instruction for how xAI should {prompt_verb} the source video.")
            }),
        );
        properties.insert(
            "video_url".to_owned(),
            json!({
                "type": "string",
                "description": "Public HTTPS MP4 URL of the source video — the `video` or `public_url` from a prior xAI Imagine result."
            }),
        );
        if self.action == XaiVideoAction::Extend {
            properties.insert(
                "duration".to_owned(),
                json!({
                    "type": "integer",
                    "description": "Desired extension duration in seconds. xAI clamps this to its supported range."
                }),
            );
        }
        json!({
            "name": self.action.name(),
            "description": format!("{verb} an existing video with xAI Imagine. This is separate from `video_generate` because video {noun} is provider-specific. `video_url` must be the public HTTPS MP4 URL from a prior Imagine result (`video` or `public_url` on files-cdn)."),
            "parameters": {
                "type": "object",
                "properties": Value::Object(properties),
                "required": ["prompt", "video_url"]
            }
        })
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let prompt = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let video_url = arguments
            .get("video_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if prompt.is_empty() {
            return media::tool_error(
                &format!(
                    "prompt is required for xAI video {}",
                    self.action.operation()
                ),
                None,
            );
        }
        if !(video_url.starts_with("http://") || video_url.starts_with("https://")) {
            return media::tool_error(
                "video_url must be a public HTTPS MP4 URL (the `video` or `public_url` from a prior Imagine result)",
                None,
            );
        }
        let config = media::media_config(&self.profile).video_gen;
        let configured_provider = config.provider.trim().to_ascii_lowercase();
        if configured_provider != "xai" {
            return json!({
                "success": false,
                "error": "xAI video edit/extend tools require `video_gen.provider` to be configured as `xai` via `hermes tools` -> Video Generation.",
                "error_type": "provider_not_configured",
                "provider": "xai"
            })
            .to_string();
        }
        let base_url = Self::base_url(&config, &self.profile);
        let duration = match self.action {
            XaiVideoAction::Edit => DEFAULT_EDIT_DURATION,
            XaiVideoAction::Extend => coerce_int(arguments.get("duration"))
                .unwrap_or(DEFAULT_EXTEND_DURATION)
                .clamp(1, MAX_EXTEND_DURATION),
        };
        let fail = |error: String, error_type: &str, model: &str| -> String {
            let mut value = json!({
                "success": false,
                "video": null,
                "error": media::bounded_redacted(&error),
                "error_type": error_type,
                "model": model,
                "prompt": prompt,
                "aspect_ratio": "16:9",
                "provider": "xai",
                "operation": self.action.operation()
            });
            media::redact_value(&mut value);
            pretty(&value)
        };
        let Some(api_key) = media::profile_env(&self.profile, "XAI_API_KEY")
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
        else {
            return fail(
                "No xAI credentials found. Sign in via `hermes auth add xai-oauth` (SuperGrok / Premium+) or set XAI_API_KEY from https://console.x.ai/.".to_owned(),
                "auth_required",
                DEFAULT_XAI_MODEL,
            );
        };
        let model = DEFAULT_XAI_MODEL;
        let mut payload = json!({
            "model": model,
            "prompt": prompt,
            "video": {"url": video_url}
        });
        if self.action == XaiVideoAction::Extend {
            payload["duration"] = json!(duration);
        }
        if let Some(options) = crate::image_external::xai_storage_options(
            &self.profile,
            "video_gen",
            "hermes-xai-video",
            "mp4",
        ) {
            payload["storage_options"] = options;
        }
        let client = match http_client(60, Duration::from_secs(120)) {
            Ok(client) => client,
            Err((error, _)) => return fail(error, "api_error", model),
        };
        let (status, bytes) = match post_json(
            &client,
            &format!("{base_url}/videos/{}", self.action.endpoint()),
            Some(&api_key),
            &payload,
        )
        .await
        {
            Ok(reply) => reply,
            Err(error) => {
                return fail(
                    format!("xAI video {} failed: {error}", self.action.operation()),
                    "api_error",
                    model,
                );
            }
        };
        if !status.is_success() {
            return fail(
                format!(
                    "xAI submit failed ({}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ),
                "api_error",
                model,
            );
        }
        let submitted: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                return fail(
                    "xAI video response was not valid JSON".to_owned(),
                    "api_error",
                    model,
                );
            }
        };
        let Some(request_id) = submitted
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return fail(
                "xAI video response did not include request_id".to_owned(),
                "api_error",
                model,
            );
        };
        let deadline = Instant::now() + POLL_TIMEOUT;
        let (status_text, body) = loop {
            if Instant::now() >= deadline {
                return fail(
                    format!(
                        "Timed out waiting for xAI video request after {}s",
                        POLL_TIMEOUT.as_secs()
                    ),
                    "timeout",
                    model,
                );
            }
            let (status, bytes) = match get_json(
                &client,
                &format!("{base_url}/videos/{request_id}"),
                Some(&api_key),
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    return fail(
                        format!("xAI video poll failed: {error}"),
                        "api_error",
                        model,
                    );
                }
            };
            if !status.is_success() {
                return fail(
                    format!(
                        "xAI video poll failed ({}): {}",
                        status.as_u16(),
                        media::error_detail(&bytes)
                    ),
                    "api_error",
                    model,
                );
            }
            let body: Value = match serde_json::from_slice(&bytes) {
                Ok(body) => body,
                Err(_) => {
                    return fail(
                        "xAI video poll was not valid JSON".to_owned(),
                        "api_error",
                        model,
                    );
                }
            };
            let status_text = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                status_text.as_str(),
                "done" | "failed" | "error" | "expired" | "cancelled"
            ) {
                break (status_text, body);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        if status_text != "done" {
            let message = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| body.get("message").and_then(Value::as_str))
                .unwrap_or("video request failed")
                .to_owned();
            return fail(message, &format!("xai_{status_text}"), model);
        }
        let video = body.get("video").cloned().unwrap_or_else(|| json!({}));
        let stored_public = video
            .pointer("/file_output/public_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let temporary = video
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let Some(public_video_url) = stored_public.or(temporary) else {
            return fail(
                "xAI video request completed without a video URL".to_owned(),
                "empty_response",
                model,
            );
        };
        let mut video_ref = public_video_url.to_owned();
        if config.xai.download_output
            && let Some(path) =
                download_video_output(&self.profile, "xai", &base_url, public_video_url).await
        {
            video_ref = path.display().to_string();
        }
        let response_model = body.get("model").and_then(Value::as_str).unwrap_or(model);
        let response_duration = video
            .get("duration")
            .and_then(Value::as_i64)
            .unwrap_or(duration);
        let mut value = json!({
            "success": true,
            "video": video_ref,
            "model": response_model,
            "prompt": prompt,
            "modality": self.action.operation(),
            "aspect_ratio": "16:9",
            "duration": response_duration,
            "provider": "xai",
            "request_id": request_id,
            "operation": self.action.operation(),
            "storage_enabled": config.xai.storage.enabled
        });
        if let Some(stored) = stored_public {
            value["public_url"] = json!(stored);
            if temporary.is_some_and(|temp| temp != stored) {
                value["temporary_url"] = json!(temporary);
            }
        }
        if let Some(file_output) = video.get("file_output") {
            for key in [
                "filename",
                "expires_at",
                "public_url_expires_at",
                "public_url_error",
                "storage_error",
            ] {
                if let Some(field) = file_output.get(key)
                    && !field.is_null()
                {
                    value[key] = field.clone();
                }
            }
        }
        if let Some(usage) = body.get("usage")
            && !usage.is_null()
        {
            value["usage"] = usage.clone();
        }
        media::redact_value(&mut value);
        pretty(&value)
    }
}

fn coerce_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extend_duration_coercion_rejects_bools_and_clamps() {
        assert_eq!(coerce_int(Some(&json!(true))), None);
        assert_eq!(coerce_int(Some(&json!("12"))), Some(12));
        assert_eq!(coerce_int(Some(&json!(4))), Some(4));
        assert_eq!(XaiVideoAction::Edit.endpoint(), "edits");
        assert_eq!(XaiVideoAction::Extend.endpoint(), "extensions");
    }
}
