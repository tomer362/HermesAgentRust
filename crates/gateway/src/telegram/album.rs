//! Telegram albums/media groups, modelled on upstream
//! `plugins/platforms/telegram/telegram_media_group.py` and `telegram_album.py`.
//!
//! Inbound updates sharing a `media_group_id` are merged into one gateway event after a short
//! debounce (`media_group_wait_seconds`, injectable clock for deterministic tests). Outbound
//! albums use `sendMediaGroup` in chunks of 10 attachments.

use std::collections::HashMap;

use crate::platform::{MessageEvent, MessageType};

pub const ALBUM_LIMIT: usize = 10;
pub const DEFAULT_MEDIA_GROUP_WAIT_MS: u64 = 1_500;
pub const MAX_MEDIA_GROUP_WAIT_MS: u64 = 10_000;

/// The `media_group_id` on a raw Telegram message, if any.
pub fn media_group_id(message: &serde_json::Value) -> Option<String> {
    message
        .get("media_group_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Merge one album item into the pending event: media lists concatenate in arrival order,
/// captions merge without losing either side, reply fields keep the first non-empty value.
pub fn merge_album_event(into: &mut MessageEvent, incoming: MessageEvent) {
    into.media.extend(incoming.media);
    if !incoming.text.trim().is_empty() {
        let existing = into.text.trim();
        let next = incoming.text.trim();
        if existing.is_empty() {
            into.text = incoming.text;
        } else if existing != next {
            into.text = format!("{}\n\n{}", into.text.trim_end(), incoming.text);
        }
    }
    if into.reply_to_message_id.is_none() {
        into.reply_to_message_id = incoming.reply_to_message_id;
    }
    if into.reply_to_text.is_none() {
        into.reply_to_text = incoming.reply_to_text;
    }
    into.reply_to_is_own_message |= incoming.reply_to_is_own_message;
    if into.timestamp.is_none() {
        into.timestamp = incoming.timestamp;
    }
    if !into.media.is_empty() {
        into.message_type = match into.message_type {
            MessageType::Command => MessageType::Command,
            _ => into.media[0].kind,
        };
    }
}

struct PendingAlbum {
    event: MessageEvent,
    due_ms: u64,
}

/// Pending inbound albums keyed by `media_group_id`.
#[derive(Default)]
pub struct AlbumBuffer {
    pending: HashMap<String, PendingAlbum>,
}

impl AlbumBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Buffer an album item, re-arming its flush deadline. Returns `false` when `group_id` is
    /// empty (caller should dispatch the event immediately).
    pub fn push(&mut self, group_id: &str, event: MessageEvent, now_ms: u64, wait_ms: u64) -> bool {
        if group_id.trim().is_empty() {
            return false;
        }
        let due_ms = now_ms.saturating_add(wait_ms.min(MAX_MEDIA_GROUP_WAIT_MS));
        match self.pending.get_mut(group_id) {
            Some(pending) => {
                merge_album_event(&mut pending.event, event);
                pending.due_ms = due_ms;
            }
            None => {
                self.pending
                    .insert(group_id.to_owned(), PendingAlbum { event, due_ms });
            }
        }
        true
    }

    /// Earliest pending flush deadline.
    pub fn next_due_ms(&self) -> Option<u64> {
        self.pending.values().map(|pending| pending.due_ms).min()
    }

    /// Pop albums whose deadline has passed (stable by group id so tests are deterministic).
    pub fn flush_due(&mut self, now_ms: u64) -> Vec<MessageEvent> {
        let mut due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.due_ms <= now_ms)
            .map(|(key, _)| key.clone())
            .collect();
        due.sort();
        due.into_iter()
            .filter_map(|key| self.pending.remove(&key).map(|pending| pending.event))
            .collect()
    }

    pub fn wait_ms_from_config(seconds: Option<f64>) -> u64 {
        let seconds = seconds
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(DEFAULT_MEDIA_GROUP_WAIT_MS as f64 / 1_000.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ms = (seconds * 1_000.0).round() as u64;
        ms.min(MAX_MEDIA_GROUP_WAIT_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{MediaAttachment, PlatformId, SessionSource};

    fn event(id: &str, text: &str, file_id: &str) -> MessageEvent {
        let mut event =
            MessageEvent::text(SessionSource::new(PlatformId::new("telegram"), "1"), text);
        event.message_id = Some(id.to_owned());
        event.media = vec![MediaAttachment {
            kind: MessageType::Photo,
            location: format!("telegram-file:{file_id}"),
            mime_type: Some("image/jpeg".to_owned()),
            file_name: Some(format!("{file_id}.jpg")),
        }];
        event.message_type = MessageType::Photo;
        event
    }

    #[test]
    fn merges_items_sharing_a_group_and_flushes_once_due() {
        let mut buffer = AlbumBuffer::new();
        assert!(buffer.push("g1", event("1", "first", "a"), 1_000, 1_500));
        assert!(buffer.push("g1", event("2", "", "b"), 1_200, 1_500));
        assert_eq!(buffer.len(), 1);
        assert!(buffer.flush_due(2_699).is_empty());
        let flushed = buffer.flush_due(2_700);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].text, "first");
        assert_eq!(flushed[0].media.len(), 2);
        assert_eq!(flushed[0].media[1].location, "telegram-file:b");
        assert!(buffer.is_empty());
    }

    #[test]
    fn duplicate_caption_is_not_repeated_and_empty_group_dispatches_immediately() {
        let mut buffer = AlbumBuffer::new();
        buffer.push("g", event("1", "same", "a"), 0, 0);
        buffer.push("g", event("2", "same", "b"), 0, 0);
        let merged = buffer.flush_due(0);
        assert_eq!(merged[0].text, "same");
        assert_eq!(merged[0].media.len(), 2);
        assert!(!buffer.push("", event("3", "x", "c"), 0, 0));
    }

    #[test]
    fn wait_seconds_are_clamped_and_invalid_values_default() {
        assert_eq!(AlbumBuffer::wait_ms_from_config(Some(0.0)), 0);
        assert_eq!(AlbumBuffer::wait_ms_from_config(Some(1.5)), 1_500);
        assert_eq!(
            AlbumBuffer::wait_ms_from_config(Some(99.0)),
            MAX_MEDIA_GROUP_WAIT_MS
        );
        assert_eq!(AlbumBuffer::wait_ms_from_config(Some(-1.0)), 1_500);
        assert_eq!(AlbumBuffer::wait_ms_from_config(Some(f64::NAN)), 1_500);
        assert_eq!(AlbumBuffer::wait_ms_from_config(None), 1_500);
    }
}
