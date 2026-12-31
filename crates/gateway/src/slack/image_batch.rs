//! Slack native multi-image batching (`send_multiple_images`): one `files_upload_v2` wire batch
//! (`files.getUploadURLExternal` per file + one `files.completeUploadExternal` call) for up to ten
//! images per chunk, with per-image fallback on failure, ported from upstream
//! `adapter_image_batch.py` and `SlackAdapter.send_multiple_images`.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::SlackPlatform;
use crate::media;
use crate::platform::{MediaAttachment, MessageType, Platform, SendErrorKind, SendResult};

const IMAGE_CHUNK: usize = 10;
const SLACK_MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024;

struct BatchUpload {
    alt: String,
    filename: String,
    bytes: Vec<u8>,
}

impl SlackPlatform {
    async fn resolve_batch_upload(&self, location: &str, alt: &str) -> Option<BatchUpload> {
        let location = location.trim();
        if location.is_empty() {
            return None;
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            let fetched =
                media::fetch_media(&self.client, location, None, &self.fetch_policy(false))
                    .await
                    .ok()?;
            let mime = fetched
                .content_type
                .unwrap_or_else(|| "image/png".to_owned());
            let ext = media::extension_for_mime(&mime, ".png");
            return Some(BatchUpload {
                alt: alt.to_owned(),
                filename: format!("image{ext}"),
                bytes: fetched.bytes,
            });
        }
        let path_text = location.strip_prefix("file://").unwrap_or(location);
        let path = Path::new(path_text);
        if !path.is_file() || self.validate_outbound_media(path_text).is_some() {
            return None;
        }
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.len() > SLACK_MAX_UPLOAD_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "image.png".to_owned());
        Some(BatchUpload {
            alt: alt.to_owned(),
            filename,
            bytes,
        })
    }

    async fn upload_and_complete_batch(
        &self,
        chat_id: &str,
        uploads: &[BatchUpload],
        captions: &[String],
        thread_ts: Option<&str>,
    ) -> SendResult {
        let team_id = self.metadata_team_id_for_chat(None, chat_id);
        self.remember_channel_team(chat_id, &team_id);
        let chat = self.dm_target(chat_id, Some(&team_id)).await;
        let mut file_ids: Vec<(String, String)> = Vec::new();
        for upload in uploads {
            let payload = match self
                .call_api(
                    "files.getUploadURLExternal",
                    &self.bot_token,
                    &json!({"filename": upload.filename, "length": upload.bytes.len()}),
                    Duration::from_secs(30),
                )
                .await
            {
                Ok(payload) => payload,
                Err(error) => return Self::failure(&error),
            };
            let Some(upload_url) = payload.get("upload_url").and_then(Value::as_str) else {
                return SendResult::failed(
                    "Slack getUploadURLExternal response missing upload_url",
                    SendErrorKind::Unknown,
                );
            };
            let Some(file_id) = payload.get("file_id").and_then(Value::as_str) else {
                return SendResult::failed(
                    "Slack getUploadURLExternal response missing file_id",
                    SendErrorKind::Unknown,
                );
            };
            let form = reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::bytes(upload.bytes.clone())
                    .file_name(upload.filename.clone()),
            );
            match self
                .client
                .post(upload_url)
                .multipart(form)
                .timeout(Duration::from_secs(60))
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => {
                    return SendResult::failed(
                        format!("Slack upload endpoint returned HTTP {}", response.status()),
                        SendErrorKind::Transient,
                    );
                }
                Err(error) => {
                    return SendResult::failed(
                        format!("Slack upload failed: {error}"),
                        SendErrorKind::Transient,
                    );
                }
            }
            file_ids.push((file_id.to_owned(), upload.filename.clone()));
        }
        let files: Vec<Value> = file_ids
            .iter()
            .map(|(id, title)| json!({"id": id, "title": title}))
            .collect();
        let mut body = json!({"files": files, "channel_id": chat});
        let initial_comment = captions
            .iter()
            .map(|caption| caption.trim())
            .filter(|caption| !caption.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !initial_comment.is_empty() {
            body["initial_comment"] = json!(initial_comment);
        }
        if let Some(thread_ts) = thread_ts.filter(|value| !value.is_empty()) {
            body["thread_ts"] = json!(thread_ts);
        }
        match self
            .call_api(
                "files.completeUploadExternal",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(payload) => {
                if let Some(thread_ts) = thread_ts.filter(|value| !value.is_empty()) {
                    self.register_bot_message_ts(&team_id, thread_ts);
                }
                let message_id = payload
                    .pointer("/files/0/id")
                    .or_else(|| payload.get("file").and_then(|file| file.get("id")))
                    .or_else(|| payload.get("ts"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| file_ids.first().map(|(id, _)| id.clone()));
                SendResult::ok(message_id)
            }
            Err(error) => {
                eprintln!(
                    "[slack] multi-image upload complete failed: {}",
                    super::redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    /// Send a batch of `(location, alt)` images as one Slack `files_upload_v2` batch per ten
    /// images, falling back to per-image delivery on failure and posting refused remote links as
    /// text so they are not lost.
    pub async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let thread_ts = Self::resolve_thread_ts(None, metadata);
        let mut delivered = false;
        for chunk in images.chunks(IMAGE_CHUNK) {
            let mut uploads = Vec::new();
            let mut captions = Vec::new();
            let mut retry: Vec<(String, String)> = Vec::new();
            for (location, alt) in chunk {
                let alt = alt.trim().to_owned();
                if let Some(upload) = self.resolve_batch_upload(location, &alt).await {
                    if !upload.alt.is_empty() {
                        captions.push(upload.alt.clone());
                    }
                    uploads.push(upload);
                    retry.push((location.clone(), alt));
                } else if location.starts_with("http://") || location.starts_with("https://") {
                    let fallback = if alt.is_empty() {
                        location.clone()
                    } else {
                        format!("{alt}\n{location}")
                    };
                    let sent = SlackPlatform::send(self, chat_id, &fallback, None, metadata).await;
                    if sent.success {
                        delivered = true;
                    }
                }
            }
            if uploads.is_empty() {
                continue;
            }
            let result = self
                .upload_and_complete_batch(chat_id, &uploads, &captions, thread_ts.as_deref())
                .await;
            if result.success {
                delivered = true;
                continue;
            }
            eprintln!(
                "[slack] multi-image batch failed, falling back per-image: {}",
                result.error.as_deref().unwrap_or("unknown error")
            );
            for (location, alt) in retry {
                let media = MediaAttachment {
                    kind: MessageType::Photo,
                    location,
                    mime_type: None,
                    file_name: None,
                };
                let sent = self
                    .send_media_with(
                        chat_id,
                        &media,
                        (!alt.is_empty()).then_some(alt.as_str()),
                        None,
                        metadata,
                    )
                    .await;
                delivered |= sent.success;
            }
        }
        if delivered {
            SendResult::ok(None)
        } else {
            SendResult::failed("all images failed to send", SendErrorKind::Unknown)
        }
    }
}
