//! Platform-backed adapter for the `message_agent` and `react_to_message` tools.
//!
//! The tools live in `hermes_tools::messaging` and only see the [`PlatformMessenger`] bridge.
//! This module connects that bridge to the gateway's connected [`Platform`] adapters, keeping
//! target parsing, chunking, capability checks and the reaction-retraction receipt server
//! side. Unknown platforms, missing chats, unsupported reactions and adapter failures all fail
//! closed with a structured error rather than falling back to another chat.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use hermes_tools::messaging::{
    AgentDelivery, ArtifactDelivery, PlatformMessenger, ReactionReceipt,
};
use serde_json::Value;

use crate::chunking::chunk_markdown_message_with;
use crate::delivery::{DeliveryResult, DeliveryTarget, OUTBOUND_DISABLED};
use crate::platform::{MediaAttachment, MessageType, Platform, PlatformId};

type ReactionKey = (String, String, String);

/// A live directory of gateway-connected platforms plus the per-message reaction the agent
/// placed (needed by platforms whose retraction API requires the emoji).
#[derive(Clone, Default)]
pub struct GatewayMessenger {
    platforms: Arc<RwLock<HashMap<PlatformId, Arc<dyn Platform>>>>,
    agent_reactions: Arc<Mutex<HashMap<ReactionKey, String>>>,
}

impl GatewayMessenger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a platform adapter for outbound delivery. Later calls replace the same id.
    pub fn register(&self, platform: Arc<dyn Platform>) {
        let id = platform.id();
        self.platforms
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, platform);
    }

    pub fn platform_ids(&self) -> Vec<PlatformId> {
        let mut ids: Vec<PlatformId> = self
            .platforms
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    fn platform(&self, name: &str) -> Result<Arc<dyn Platform>, String> {
        let id = PlatformId::new(name);
        self.platforms
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("platform {name:?} is not connected to this gateway"))
    }

    /// Send one cron delivery target (text plus optional media attachments) through the
    /// connected platform adapters. This is the live bridge used by the standalone daemon and
    /// the delivery queue drain: it reuses the same chunking, thread metadata and media
    /// capability checks as the agent messaging tools, and fails closed on unknown platforms,
    /// missing chat ids, unusable targets and media rejections.
    pub async fn send_delivery(
        &self,
        target: &DeliveryTarget,
        content: &str,
        media: &[PathBuf],
    ) -> DeliveryResult {
        self.send_cron_delivery(target, content, media, true).await
    }

    /// Cron delivery variant carrying `cron.delivery.notify` (default true) so final sends ring
    /// even on platforms whose default favors silent "important" notifications. The notify bit
    /// rides every chunk and media upload, with or without a thread metadata block.
    pub async fn send_cron_delivery(
        &self,
        target: &DeliveryTarget,
        content: &str,
        media: &[PathBuf],
        notify: bool,
    ) -> DeliveryResult {
        self.send_cron_delivery_for_job(target, content, media, notify, None)
            .await
    }

    /// Cron delivery with the job identity attached to the platform metadata block (upstream
    /// `_live_route_metadata`: `job_id`, `thread_id` when present, and `notify`).
    pub async fn send_cron_delivery_for_job(
        &self,
        target: &DeliveryTarget,
        content: &str,
        media: &[PathBuf],
        notify: bool,
        job_id: Option<&str>,
    ) -> DeliveryResult {
        let target_string = target.to_target_string();
        let fail = |error: String| DeliveryResult {
            target: target_string.clone(),
            success: false,
            message_id: None,
            error: Some(error),
        };
        if let Some(raw) = &target.unknown_platform {
            return fail(format!("unknown_platform: {raw}"));
        }
        let platform_name = target.platform.as_str().to_ascii_lowercase();
        if platform_name == "local" {
            return fail(OUTBOUND_DISABLED.to_owned());
        }
        if platform_name == "bot-chat" {
            return fail(
                "unsupported_target: bot-chat delivery is machine-local and not wired in this port"
                    .to_owned(),
            );
        }
        let Some(chat_id) = target
            .chat_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return fail(format!(
                "unsupported_target: no home channel configured for platform {platform_name:?}"
            ));
        };
        if content.trim().is_empty() && media.is_empty() {
            return fail("delivery content is empty".to_owned());
        }
        let platform = match self.platform(&platform_name) {
            Ok(platform) => platform,
            Err(error) => return fail(error),
        };
        let capabilities = platform.capabilities();
        let mut message_id = None;
        let mut errors = Vec::new();
        if !content.trim().is_empty() {
            let chunks = match capabilities.max_message_length {
                Some(limit) => chunk_markdown_message_with(content, limit, |part| {
                    capabilities.length_unit.measure(part)
                }),
                None => vec![content.to_owned()],
            };
            let metadata_value = {
                let mut metadata = serde_json::Map::new();
                if let Some(job_id) = job_id.filter(|value| !value.trim().is_empty()) {
                    metadata.insert("job_id".to_owned(), serde_json::json!(job_id));
                }
                if let Some(thread) = &target.thread_id {
                    metadata.insert("thread_id".to_owned(), serde_json::json!(thread));
                }
                metadata.insert("notify".to_owned(), serde_json::json!(notify));
                serde_json::Value::Object(metadata)
            };
            for chunk in &chunks {
                let result = platform
                    .send(chat_id, chunk, None, Some(&metadata_value))
                    .await;
                if !result.success {
                    errors.push(format!(
                        "{} rejected the message: {}",
                        platform.id(),
                        result.error.as_deref().unwrap_or("unknown error")
                    ));
                    break;
                }
                if let Some(id) = result.message_id {
                    message_id = Some(id);
                }
            }
        }
        for path in media {
            match self
                .upload_artifact(
                    &platform_name,
                    chat_id,
                    target.thread_id.as_deref(),
                    path,
                    None,
                )
                .await
            {
                Ok(delivery) => {
                    if let Some(id) = delivery.message_id {
                        message_id = Some(id);
                    }
                }
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            DeliveryResult {
                target: target_string,
                success: true,
                message_id,
                error: None,
            }
        } else {
            fail(errors.join("; "))
        }
    }
}

fn parse_target(target: &str) -> Result<(String, String, Option<String>), String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("target is required".to_owned());
    }
    let mut parts = target.splitn(3, ':');
    let platform = parts.next().unwrap_or_default().trim();
    let chat_id = parts.next().unwrap_or_default().trim();
    let thread_id = parts
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if platform.is_empty() || chat_id.is_empty() {
        return Err(format!(
            "target {target:?} must use '<platform>:<chat_id>[:<thread_id>]' with a connected platform and chat id"
        ));
    }
    if platform.eq_ignore_ascii_case("local") {
        return Err("target 'local' is not a platform chat and cannot be messaged".to_owned());
    }
    Ok((platform.to_ascii_lowercase(), chat_id.to_owned(), thread_id))
}

#[async_trait]
impl PlatformMessenger for GatewayMessenger {
    async fn send_agent_message(
        &self,
        target: &str,
        body: &str,
        _expects_reply: bool,
    ) -> Result<AgentDelivery, String> {
        if body.trim().is_empty() {
            return Err("message body is empty".to_owned());
        }
        let (platform_name, chat_id, thread_id) = parse_target(target)?;
        let platform = self.platform(&platform_name)?;
        let capabilities = platform.capabilities();
        let chunks = match capabilities.max_message_length {
            Some(limit) => chunk_markdown_message_with(body, limit, |part| {
                capabilities.length_unit.measure(part)
            }),
            None => vec![body.to_owned()],
        };
        let metadata = thread_id
            .as_ref()
            .map(|thread| serde_json::json!({"thread_id": thread}));
        let mut message_id = None;
        for chunk in &chunks {
            let result = platform
                .send(&chat_id, chunk, None, metadata.as_ref())
                .await;
            if !result.success {
                return Err(format!(
                    "{} rejected the message: {}",
                    platform.id(),
                    result.error.as_deref().unwrap_or("unknown error")
                ));
            }
            if let Some(id) = result.message_id {
                message_id = Some(id);
            }
        }
        Ok(AgentDelivery {
            target: target.trim().to_owned(),
            platform: Some(platform.id().to_string()),
            chat_id: Some(chat_id),
            message_id,
        })
    }

    async fn react(
        &self,
        platform_name: &str,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<ReactionReceipt, String> {
        let platform_name = platform_name.trim().to_ascii_lowercase();
        let chat_id = chat_id.trim();
        let message_id = message_id.trim();
        let emoji = emoji.trim();
        if chat_id.is_empty() || message_id.is_empty() {
            return Err("react requires a chat_id and message_id".to_owned());
        }
        let platform = self.platform(&platform_name)?;
        if !platform.capabilities().supports_reactions {
            return Err(format!(
                "platform {platform_name:?} does not support reactions"
            ));
        }
        let key = (
            platform_name.clone(),
            chat_id.to_owned(),
            message_id.to_owned(),
        );
        if emoji.is_empty() {
            let previous = self
                .agent_reactions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "no agent reaction to retract on {platform_name}:{chat_id}:{message_id}"
                    )
                })?;
            let result = platform
                .remove_reaction(chat_id, message_id, &previous)
                .await;
            if !result.success {
                return Err(format!(
                    "{} rejected reaction removal: {}",
                    platform.id(),
                    result.error.as_deref().unwrap_or("unknown error")
                ));
            }
            self.agent_reactions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
            return Ok(ReactionReceipt {
                platform: platform_name,
                chat_id: chat_id.to_owned(),
                message_id: message_id.to_owned(),
                emoji: previous,
                removed: true,
            });
        }
        let result = platform.react(chat_id, message_id, emoji).await;
        if !result.success {
            return Err(format!(
                "{} rejected the reaction: {}",
                platform.id(),
                result.error.as_deref().unwrap_or("unknown error")
            ));
        }
        self.agent_reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, emoji.to_owned());
        Ok(ReactionReceipt {
            platform: platform_name,
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            emoji: emoji.to_owned(),
            removed: false,
        })
    }
    async fn send_notification(
        &self,
        platform_name: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        body: &str,
        metadata: Option<&Value>,
    ) -> Result<AgentDelivery, String> {
        if body.trim().is_empty() {
            return Err("notification body is empty".to_owned());
        }
        let platform_name = platform_name.trim().to_ascii_lowercase();
        let chat_id = chat_id.trim();
        if platform_name.is_empty() || chat_id.is_empty() {
            return Err("send_notification requires a platform and chat_id".to_owned());
        }
        if platform_name == "local" {
            return Err("target 'local' is not a platform chat and cannot be messaged".to_owned());
        }
        let platform = self.platform(&platform_name)?;
        let capabilities = platform.capabilities();
        let chunks = match capabilities.max_message_length {
            Some(limit) => chunk_markdown_message_with(body, limit, |part| {
                capabilities.length_unit.measure(part)
            }),
            None => vec![body.to_owned()],
        };
        let mut merged = metadata
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            merged
                .entry("thread_id".to_owned())
                .or_insert_with(|| Value::String(thread_id.to_owned()));
        }
        let metadata_value = (!merged.is_empty()).then_some(Value::Object(merged));
        let mut final_message_id = None;
        for chunk in &chunks {
            let result = platform
                .send(chat_id, chunk, None, metadata_value.as_ref())
                .await;
            if !result.success {
                return Err(format!(
                    "{} rejected the notification: {}",
                    platform.id(),
                    result.error.as_deref().unwrap_or("unknown error")
                ));
            }
            if result.message_id.is_some() {
                final_message_id = result.message_id;
            }
        }
        Ok(AgentDelivery {
            target: format!("{platform_name}:{chat_id}"),
            platform: Some(platform.id().to_string()),
            chat_id: Some(chat_id.to_owned()),
            message_id: final_message_id,
        })
    }

    async fn upload_artifact(
        &self,
        platform_name: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        path: &std::path::Path,
        _metadata: Option<&Value>,
    ) -> Result<ArtifactDelivery, String> {
        let platform_name = platform_name.trim().to_ascii_lowercase();
        let chat_id = chat_id.trim();
        if platform_name.is_empty() || chat_id.is_empty() {
            return Err("upload_artifact requires a platform and chat_id".to_owned());
        }
        let platform = self.platform(&platform_name)?;
        if !platform.capabilities().supports_media {
            return Err(format!(
                "platform {platform_name:?} does not support artifact uploads"
            ));
        }
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|_| format!("artifact file is unavailable: {}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!(
                "artifact path is not a regular file: {}",
                path.display()
            ));
        }
        let location = std::fs::canonicalize(path)
            .map_err(|error| format!("resolve artifact path: {error}"))?
            .to_string_lossy()
            .into_owned();
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let kind = match extension.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" => MessageType::Photo,
            "mp4" | "mov" | "avi" | "mkv" | "webm" | "3gp" => MessageType::Video,
            "ogg" | "opus" | "mp3" | "wav" | "m4a" | "flac" => MessageType::Audio,
            _ => MessageType::Document,
        };
        let attachment = MediaAttachment {
            kind,
            location: location.clone(),
            mime_type: None,
            file_name: path
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::to_owned),
        };
        let result = platform.send_media(chat_id, &attachment, None).await;
        if !result.success {
            return Err(format!(
                "{} rejected artifact upload {}: {}",
                platform.id(),
                path.display(),
                result.error.as_deref().unwrap_or("unknown error")
            ));
        }
        let mut target = format!("{platform_name}:{chat_id}");
        if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            target.push(':');
            target.push_str(thread_id);
        }
        Ok(ArtifactDelivery {
            target,
            platform: Some(platform.id().to_string()),
            chat_id: Some(chat_id.to_owned()),
            path: location,
            message_id: result.message_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PlatformCapabilities, SendResult};
    use serde_json::Value;

    struct FakePlatform {
        id: PlatformId,
        supports_reactions: bool,
        fail: bool,
        sent: Mutex<Vec<(String, String, Option<Value>)>>,
        reactions: Mutex<Vec<(String, String, String)>>,
        removed: Mutex<Vec<(String, String, String)>>,
    }

    impl FakePlatform {
        fn new(id: &str, supports_reactions: bool) -> Self {
            Self {
                id: PlatformId::new(id),
                supports_reactions,
                fail: false,
                sent: Mutex::default(),
                reactions: Mutex::default(),
                removed: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl Platform for FakePlatform {
        fn id(&self) -> PlatformId {
            self.id.clone()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                supports_reactions: self.supports_reactions,
                supports_media: true,
                max_message_length: Some(2_000),
                ..PlatformCapabilities::default()
            }
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            chat_id: &str,
            content: &str,
            _reply_to: Option<&str>,
            metadata: Option<&Value>,
        ) -> SendResult {
            if self.fail {
                return SendResult::failed("blocked", crate::platform::SendErrorKind::Forbidden);
            }
            self.sent.lock().unwrap().push((
                chat_id.to_owned(),
                content.to_owned(),
                metadata.cloned(),
            ));
            SendResult::ok(Some("m-1".to_owned()))
        }
        async fn send_media(
            &self,
            _chat_id: &str,
            _media: &MediaAttachment,
            _caption: Option<&str>,
        ) -> SendResult {
            SendResult::ok(Some("m-media".to_owned()))
        }
        async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
            if self.fail {
                return SendResult::failed("no", crate::platform::SendErrorKind::Unknown);
            }
            self.reactions.lock().unwrap().push((
                chat_id.to_owned(),
                message_id.to_owned(),
                emoji.to_owned(),
            ));
            SendResult::ok(Some(message_id.to_owned()))
        }
        async fn remove_reaction(
            &self,
            chat_id: &str,
            message_id: &str,
            emoji: &str,
        ) -> SendResult {
            if self.fail {
                return SendResult::failed("no", crate::platform::SendErrorKind::Unknown);
            }
            self.removed.lock().unwrap().push((
                chat_id.to_owned(),
                message_id.to_owned(),
                emoji.to_owned(),
            ));
            SendResult::ok(Some(message_id.to_owned()))
        }
    }

    #[tokio::test]
    async fn delivery_bridge_sends_text_media_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("report.txt");
        std::fs::write(&file, "hello").unwrap();
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        let target = DeliveryTarget::parse("telegram:42:7", None, |name| name == "telegram");
        let result = messenger
            .send_delivery(&target, "report", std::slice::from_ref(&file))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("m-media"));
        {
            let sent = fake.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "42");
            assert_eq!(
                sent[0].2,
                Some(serde_json::json!({"thread_id": "7", "notify": true}))
            );
        }

        let unknown = DeliveryTarget::parse("nope:1", None, |_| false);
        let failed = messenger.send_delivery(&unknown, "x", &[]).await;
        assert!(!failed.success);
        assert!(
            failed
                .error
                .as_deref()
                .unwrap()
                .starts_with("unknown_platform:")
        );
        let missing = DeliveryTarget::parse("discord:1", None, |_| true);
        let failed = messenger.send_delivery(&missing, "x", &[]).await;
        assert!(!failed.success);
        assert!(failed.error.unwrap().contains("not connected"));
    }

    #[tokio::test]
    async fn cron_delivery_bridge_carries_notify_without_thread_metadata() {
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        let target = DeliveryTarget::parse("telegram:42", None, |name| name == "telegram");
        let result = messenger
            .send_cron_delivery(&target, "brief", &[], false)
            .await;
        assert!(result.success, "{result:?}");
        let sent = fake.sent.lock().unwrap();
        assert_eq!(sent[0].2, Some(serde_json::json!({"notify": false})));
    }

    #[tokio::test]
    async fn sends_to_registered_platform_with_thread_metadata() {
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        let delivery = messenger
            .send_agent_message("telegram:42:topic-7", "hello", true)
            .await
            .unwrap();
        assert_eq!(delivery.platform.as_deref(), Some("telegram"));
        assert_eq!(delivery.chat_id.as_deref(), Some("42"));
        assert_eq!(delivery.message_id.as_deref(), Some("m-1"));
        {
            let sent = fake.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "42");
            assert_eq!(sent[0].2, Some(serde_json::json!({"thread_id": "topic-7"})));
        }
    }

    #[tokio::test]
    async fn rejects_unknown_malformed_and_local_targets() {
        let messenger = GatewayMessenger::new();
        assert!(
            messenger
                .send_agent_message("telegram:1", "hello", true)
                .await
                .is_err()
        );
        assert!(
            messenger
                .send_agent_message("missing:1", "hello", true)
                .await
                .is_err()
        );
        assert!(
            messenger
                .send_agent_message("local:1", "hello", true)
                .await
                .is_err()
        );
        assert!(
            messenger
                .send_agent_message("flatname", "hello", true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn reaction_requires_capability_and_tracks_retraction_emoji() {
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("discord", true));
        messenger.register(fake.clone());
        let receipt = messenger.react("discord", "c", "m", "🔥").await.unwrap();
        assert!(!receipt.removed);
        assert_eq!(fake.reactions.lock().unwrap().len(), 1);
        let removed = messenger.react("discord", "c", "m", "").await.unwrap();
        assert!(removed.removed);
        assert_eq!(removed.emoji, "🔥");
        {
            let removed_call = fake.removed.lock().unwrap();
            assert_eq!(removed_call[0].2, "🔥");
        }
        assert!(messenger.react("discord", "c", "m", "").await.is_err());

        let unsupported = GatewayMessenger::new();
        unsupported.register(Arc::new(FakePlatform::new("telegram", false)));
        assert!(unsupported.react("telegram", "c", "m", "👍").await.is_err());
    }
}
