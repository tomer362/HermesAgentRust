//! Discord native multi-image batch upload (up to 10 attachments per message), ported from
//! upstream `adapter_media.py` `send_multiple_images`.

use std::path::Path;

use serde_json::json;

use super::{DiscordPlatform, id_text};
use crate::media;
use crate::platform::{MessageType, SendErrorKind, SendResult};

const IMAGE_CHUNK: usize = 10;

struct BatchImage {
    filename: String,
    bytes: Vec<u8>,
    mime: Option<String>,
}

impl DiscordPlatform {
    async fn resolve_batch_image(&self, location: &str) -> Option<BatchImage> {
        let location = location.trim();
        if location.is_empty() {
            return None;
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            let fetched = media::fetch_media(&self.client, location, None, &self.download_policy())
                .await
                .ok()?;
            let mime = fetched
                .content_type
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "image/png".to_owned());
            let ext = media::extension_for_mime(&mime, ".png");
            return Some(BatchImage {
                filename: format!("image{ext}"),
                bytes: fetched.bytes,
                mime: Some(mime),
            });
        }
        let path_text = location.strip_prefix("file://").unwrap_or(location);
        let path = Path::new(path_text);
        if !path.is_file() {
            return None;
        }
        if self.validate_outbound_media(path_text).is_some() {
            return None;
        }
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.len() > super::DISCORD_DEFAULT_UPLOAD_LIMIT_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "image.png".to_owned());
        Some(BatchImage {
            filename,
            bytes,
            mime: None,
        })
    }

    async fn send_image_batch_chunk(
        &self,
        target: &str,
        caption: Option<&str>,
        images: &[BatchImage],
    ) -> Result<String, String> {
        let payload = json!({
            "content": caption.unwrap_or(""),
            "allowed_mentions": self.config.allowed_mentions.payload(),
        });
        let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
        for (index, image) in images.iter().enumerate() {
            let mut part = reqwest::multipart::Part::bytes(image.bytes.clone())
                .file_name(image.filename.clone());
            if let Some(mime) = image.mime.as_deref()
                && let Ok(with_mime) = reqwest::multipart::Part::bytes(image.bytes.clone())
                    .file_name(image.filename.clone())
                    .mime_str(mime)
            {
                part = with_mime;
            }
            form = form.part(format!("files[{index}]"), part);
        }
        let path = format!("channels/{target}/messages");
        let message = self
            .request_multipart(&path, form, std::time::Duration::from_secs(60))
            .await
            .map_err(|error| error.to_string())?;
        let attachments = message
            .get("attachments")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len);
        if attachments == Some(0) {
            return Err("Discord accepted the message but attached no files".to_owned());
        }
        let id = id_text(message.get("id"));
        self.record_bot_thread(target);
        id.ok_or_else(|| "Discord message response missing id".to_owned())
    }

    /// Send images as Discord messages with up to 10 attachments each. Images that fail to
    /// resolve are skipped; a failed batch falls back to per-image delivery for that chunk.
    pub async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        if self.is_forum_channel(&target)
            && metadata
                .and_then(|metadata| metadata.get("thread_id"))
                .is_none()
        {
            let mut delivered = false;
            for (location, alt) in images {
                let media = crate::platform::MediaAttachment {
                    kind: MessageType::Photo,
                    location: location.clone(),
                    mime_type: None,
                    file_name: None,
                };
                let caption = alt.trim();
                let result = self
                    .send_media_with(
                        &target,
                        &media,
                        (!caption.is_empty()).then_some(caption),
                        None,
                        metadata,
                    )
                    .await;
                delivered |= result.success;
            }
            return if delivered {
                SendResult::ok(None)
            } else {
                SendResult::failed("all images failed to send", SendErrorKind::Unknown)
            };
        }
        let mut delivered = false;
        let mut last_id = None;
        for chunk in images.chunks(IMAGE_CHUNK) {
            let caption = chunk
                .iter()
                .map(|(_, alt)| alt.trim())
                .find(|alt| !alt.is_empty());
            let mut resolved = Vec::new();
            for (location, _) in chunk {
                if let Some(image) = self.resolve_batch_image(location).await {
                    resolved.push(image);
                }
            }
            if resolved.is_empty() {
                continue;
            }
            match self
                .send_image_batch_chunk(&target, caption, &resolved)
                .await
            {
                Ok(id) => {
                    delivered = true;
                    last_id = Some(id);
                }
                Err(error) => {
                    eprintln!(
                        "[discord] multi-image batch failed, falling back per-image: {error}"
                    );
                    for (location, alt) in chunk {
                        let media = crate::platform::MediaAttachment {
                            kind: MessageType::Photo,
                            location: location.clone(),
                            mime_type: None,
                            file_name: None,
                        };
                        let caption = alt.trim();
                        let result = self
                            .send_media_with(
                                &target,
                                &media,
                                (!caption.is_empty()).then_some(caption),
                                None,
                                metadata,
                            )
                            .await;
                        if result.success {
                            delivered = true;
                            last_id = result.message_id.or(last_id);
                        }
                    }
                }
            }
        }
        if delivered {
            SendResult::ok(last_id)
        } else {
            SendResult::failed("all images failed to send", SendErrorKind::Unknown)
        }
    }
}
