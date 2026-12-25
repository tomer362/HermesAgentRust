//! Discord forum-channel posting.
//!
//! Forum channels reject ordinary channel sends: a message becomes a new thread whose starter
//! message carries the content/attachments. Ports `_send_to_forum`, `_forum_post_file`,
//! `_forum_thread_parts` and `_derive_forum_thread_name` from upstream
//! `plugins/platforms/discord/adapter.py` / `adapter_media.py`.

use std::time::Duration;

use serde_json::{Value, json};

use super::DiscordPlatform;
use crate::platform::{SendErrorKind, SendResult};

/// Discord channel type value for a forum parent channel.
pub const FORUM_CHANNEL_TYPE: i64 = 15;
/// Upstream i18n default title for a forum post with no usable first line.
pub const DEFAULT_FORUM_TITLE: &str = "New post";
const FORUM_TITLE_LIMIT: usize = 100;

/// Upstream `_derive_forum_thread_name`: first line, leading `#` stripped, capped at 100 chars.
pub fn derive_forum_thread_name(content: &str) -> String {
    let first_line = content
        .trim()
        .split('\n')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('#')
        .trim();
    let name = if first_line.is_empty() {
        DEFAULT_FORUM_TITLE
    } else {
        first_line
    };
    name.chars().take(FORUM_TITLE_LIMIT).collect()
}

fn truncate_content(content: &str, limit: usize) -> String {
    if content.chars().count() <= limit {
        return content.to_owned();
    }
    content.chars().take(limit).collect()
}

impl DiscordPlatform {
    /// Whether a cached channel id is a forum parent (`channel_type == 15`).
    pub fn is_forum_channel(&self, channel_id: &str) -> bool {
        self.channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel_id)
            .is_some_and(|info| info.channel_type == Some(FORUM_CHANNEL_TYPE))
    }

    async fn forum_create_with_rate_limit(
        &self,
        forum_channel_id: &str,
        body: &Value,
    ) -> Result<Value, super::ApiError> {
        let path = format!("channels/{forum_channel_id}/threads");
        let mut attempt = 0;
        loop {
            match self
                .request(
                    reqwest::Method::POST,
                    &path,
                    Some(body),
                    Duration::from_secs(30),
                )
                .await
            {
                Ok(payload) => return Ok(payload),
                Err(error)
                    if error.status == Some(429) && attempt < super::MAX_RATE_LIMIT_RETRIES =>
                {
                    let wait = error
                        .retry_after
                        .unwrap_or(1.0)
                        .clamp(0.0, super::MAX_RETRY_AFTER_SECS);
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn forum_thread_parts(payload: &Value) -> (Option<String>, Option<String>) {
        let thread_id = super::id_text(payload.get("id"));
        let starter_id = payload
            .get("message")
            .and_then(|message| super::id_text(message.get("id")))
            .or_else(|| thread_id.clone());
        (thread_id, starter_id)
    }

    /// Create a forum thread post with the first chunk as starter and follow-up chunks posted in
    /// the new thread (forum channels reject direct channel sends).
    pub(super) async fn send_to_forum(&self, forum_channel_id: &str, content: &str) -> SendResult {
        let formatted = super::format_message(content);
        let chunks = if formatted.chars().count() > super::MAX_MESSAGE_LENGTH {
            crate::chunking::chunk_markdown_message(&formatted, super::MAX_MESSAGE_LENGTH)
        } else {
            vec![formatted]
        };
        let thread_name = derive_forum_thread_name(content);
        let starter = chunks
            .first()
            .cloned()
            .unwrap_or_else(|| thread_name.clone());
        let body = json!({
            "name": thread_name,
            "type": 11,
            "auto_archive_duration": 1440,
            "message": {
                "content": starter,
                "allowed_mentions": self.config.allowed_mentions.payload(),
            },
        });
        let payload = match self
            .forum_create_with_rate_limit(forum_channel_id, &body)
            .await
        {
            Ok(payload) => payload,
            Err(error) => {
                eprintln!(
                    "[discord] Failed to create forum thread in {forum_channel_id}: {}",
                    super::redact(&error.to_string(), self.token())
                );
                return SendResult::failed(
                    format!("Forum thread creation failed: {error}"),
                    error.kind(),
                );
            }
        };
        let (thread_id, starter_id) = Self::forum_thread_parts(&payload);
        let Some(thread_id) = thread_id else {
            return SendResult::failed(
                "Discord forum thread response missing id",
                SendErrorKind::Unknown,
            );
        };
        self.record_bot_thread(&thread_id);
        let mut ids = Vec::new();
        for chunk in chunks.iter().skip(1) {
            match self.send_chunk(&thread_id, chunk, None).await {
                Ok(Some(id)) => ids.push(id),
                Ok(None) => {}
                Err(error) => {
                    eprintln!(
                        "[discord] Failed to send follow-up chunk to forum thread {thread_id}: {}",
                        super::redact(&error.to_string(), self.token())
                    );
                }
            }
        }
        let mut result = SendResult::ok(starter_id.or(Some(thread_id)));
        result.continuation_message_ids = ids;
        result
    }

    /// Create a forum thread whose starter message carries one file attachment.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn forum_post_file(
        &self,
        forum_channel_id: &str,
        content: Option<&str>,
        file_bytes: Vec<u8>,
        file_name: &str,
        mime: Option<&str>,
        thread_name: Option<&str>,
    ) -> SendResult {
        let caption = content.unwrap_or("").trim().to_owned();
        let hint = if !caption.is_empty() {
            caption.as_str()
        } else {
            file_name
        };
        let thread_name = thread_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| name.chars().take(FORUM_TITLE_LIMIT).collect::<String>())
            .unwrap_or_else(|| derive_forum_thread_name(hint));
        let payload = json!({
            "name": thread_name,
            "type": 11,
            "auto_archive_duration": 1440,
            "message": {
                "content": truncate_content(
                    &super::format_message(&caption),
                    super::MAX_MESSAGE_LENGTH,
                ),
                "allowed_mentions": self.config.allowed_mentions.payload(),
                "attachments": [{"id": 0, "filename": file_name}],
            },
        });
        let mut part =
            reqwest::multipart::Part::bytes(file_bytes.clone()).file_name(file_name.to_owned());
        if let Some(mime) = mime
            && let Ok(with_mime) = reqwest::multipart::Part::bytes(file_bytes)
                .file_name(file_name.to_owned())
                .mime_str(mime)
        {
            part = with_mime;
        }
        let form = reqwest::multipart::Form::new()
            .text("payload_json", payload.to_string())
            .part("files[0]", part);
        let path = format!("channels/{forum_channel_id}/threads");
        let response = match self
            .request_multipart(&path, form, Duration::from_secs(60))
            .await
        {
            Ok(response) => response,
            Err(error) => {
                eprintln!(
                    "[discord] Failed to create forum thread with file in {forum_channel_id}: {}",
                    super::redact(&error.to_string(), self.token())
                );
                return SendResult::failed(
                    format!("Forum thread creation failed: {error}"),
                    error.kind(),
                );
            }
        };
        let (thread_id, starter_id) = Self::forum_thread_parts(&response);
        if let Some(thread_id) = thread_id.as_deref() {
            self.record_bot_thread(thread_id);
        }
        let attachments = response
            .get("message")
            .and_then(|message| message.get("attachments"))
            .or_else(|| response.get("attachments"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if attachments == 0 {
            eprintln!(
                "[discord] Forum thread {} starter has no attachments for {file_name}",
                thread_id.as_deref().unwrap_or("unknown")
            );
            let mut failed = SendResult::failed(
                format!("Discord created the forum thread but attached no files ({file_name})"),
                SendErrorKind::Unknown,
            );
            failed.message_id = starter_id;
            return failed;
        }
        SendResult::ok(starter_id.or(thread_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forum_thread_names_use_first_line_without_hashes_and_cap_at_100() {
        assert_eq!(
            derive_forum_thread_name("## Nightly report\nbody"),
            "Nightly report"
        );
        assert_eq!(derive_forum_thread_name("   \nrest"), "rest");
        assert_eq!(derive_forum_thread_name("   \n  "), DEFAULT_FORUM_TITLE);
        assert_eq!(derive_forum_thread_name(""), DEFAULT_FORUM_TITLE);
        assert_eq!(
            derive_forum_thread_name(&"x".repeat(150)).chars().count(),
            100
        );
    }
}
