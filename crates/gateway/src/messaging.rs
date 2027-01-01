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
    AgentDelivery, ArtifactDelivery, KanbanWakeRequest, PlatformMessenger, ReactionReceipt,
};
use serde_json::Value;

use crate::chunking::chunk_markdown_message_with;
use crate::dead_targets::DeadTargetRegistry;
use crate::delivery::{
    DEAD_TARGET_ERROR, DeliveryResult, DeliveryTarget, OUTBOUND_DISABLED, PARTIAL_DELIVERY_PREFIX,
    is_silence_narration,
};
use crate::platform::{MediaAttachment, MessageType, Platform, PlatformId};

pub mod outbound;

type ReactionKey = (String, String, String);

/// A live directory of gateway-connected platforms plus the per-message reaction the agent
/// placed (needed by platforms whose retraction API requires the emoji).
#[derive(Clone)]
pub struct GatewayMessenger {
    platforms: Arc<RwLock<HashMap<PlatformId, Arc<dyn Platform>>>>,
    agent_reactions: Arc<Mutex<HashMap<ReactionKey, String>>>,
    dead_targets: Option<Arc<DeadTargetRegistry>>,
    filter_silence_narration: bool,
}

impl Default for GatewayMessenger {
    fn default() -> Self {
        Self {
            platforms: Arc::default(),
            agent_reactions: Arc::default(),
            dead_targets: None,
            filter_silence_narration: true,
        }
    }
}

fn partial_error(delivered: usize, total: usize, error: &str) -> String {
    format!(
        "{PARTIAL_DELIVERY_PREFIX} delivered {delivered}/{total} chunks before failure: {error}"
    )
}

impl GatewayMessenger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the persistent dead-target registry used by cron deliveries (short-circuit known
    /// unreachable chats and self-heal successful sends).
    #[must_use]
    pub fn with_dead_targets(mut self, registry: Arc<DeadTargetRegistry>) -> Self {
        self.dead_targets = Some(registry);
        self
    }

    /// Configure silence-narration suppression for non-cron deliveries (default on).
    #[must_use]
    pub fn with_silence_filter(mut self, enabled: bool) -> Self {
        self.filter_silence_narration = enabled;
        self
    }

    fn report_dead_target_outcome(&self, platform: &str, chat_id: &str, error: Option<&str>) {
        let Some(registry) = self.dead_targets.as_deref() else {
            return;
        };
        crate::dead_targets::record_send_outcome(registry, platform, chat_id, error);
    }

    fn dead_target_short_circuit(&self, platform: &str, chat_id: &str) -> Option<String> {
        let registry = self.dead_targets.as_deref()?;
        registry
            .is_dead(platform, Some(chat_id))
            .then(|| DEAD_TARGET_ERROR.to_owned())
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
        if self
            .dead_targets
            .as_deref()
            .is_some_and(|registry| registry.is_dead(&platform_name, Some(chat_id)))
        {
            return fail(DEAD_TARGET_ERROR.to_owned());
        }
        if job_id.is_none()
            && media.is_empty()
            && self.filter_silence_narration
            && is_silence_narration(content)
        {
            return DeliveryResult {
                target: target_string,
                success: true,
                message_id: None,
                error: None,
            };
        }
        let platform = match self.platform(&platform_name) {
            Ok(platform) => platform,
            Err(error) => return fail(error),
        };
        let capabilities = platform.capabilities();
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
        let mut message_id = None;
        let mut errors = Vec::new();
        let mut delivered = 0usize;
        let total_parts = (if content.trim().is_empty() { 0 } else { 1 }) + media.len();
        let mut total_chunks_estimate = total_parts;
        if !content.trim().is_empty() {
            let chunks = match capabilities.max_message_length {
                Some(limit) => chunk_markdown_message_with(content, limit, |part| {
                    capabilities.length_unit.measure(part)
                }),
                None => vec![content.to_owned()],
            };
            total_chunks_estimate = chunks.len() + media.len();
            for chunk in &chunks {
                let result = platform
                    .send(chat_id, chunk, None, Some(&metadata_value))
                    .await;
                if !result.success {
                    let error = format!(
                        "{} rejected the message: {}",
                        platform.id(),
                        result.error.as_deref().unwrap_or("unknown error")
                    );
                    errors.push(if delivered > 0 {
                        partial_error(delivered, total_chunks_estimate, &error)
                    } else {
                        error
                    });
                    break;
                }
                delivered += 1;
                if let Some(id) = result.message_id {
                    message_id = Some(id);
                }
            }
        }
        if errors.is_empty() {
            for path in media {
                match self
                    .upload_artifact_with_metadata(
                        &platform_name,
                        chat_id,
                        target.thread_id.as_deref(),
                        path,
                        Some(&metadata_value),
                    )
                    .await
                {
                    Ok(delivery) => {
                        delivered += 1;
                        if let Some(id) = delivery.message_id {
                            message_id = Some(id);
                        }
                    }
                    Err(error) => {
                        errors.push(if delivered > 0 {
                            partial_error(delivered, total_chunks_estimate, &error)
                        } else {
                            error
                        });
                        break;
                    }
                }
            }
        }
        if errors.is_empty() {
            self.report_dead_target_outcome(&platform_name, chat_id, None);
            DeliveryResult {
                target: target_string,
                success: true,
                message_id,
                error: None,
            }
        } else {
            let error = errors.join("; ");
            self.report_dead_target_outcome(&platform_name, chat_id, Some(&error));
            fail(error)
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
        if let Some(error) = self.dead_target_short_circuit(&platform_name, &chat_id) {
            return Err(error);
        }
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
        for (delivered, chunk) in chunks.iter().enumerate() {
            let result = platform
                .send(&chat_id, chunk, None, metadata.as_ref())
                .await;
            if !result.success {
                let detail = result.error.as_deref().unwrap_or("unknown error");
                let error = format!("{} rejected the message: {detail}", platform.id(),);
                self.report_dead_target_outcome(&platform_name, &chat_id, Some(detail));
                return Err(if delivered > 0 {
                    partial_error(delivered, chunks.len(), &error)
                } else {
                    error
                });
            }
            if let Some(id) = result.message_id {
                message_id = Some(id);
            }
        }
        self.report_dead_target_outcome(&platform_name, &chat_id, None);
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
        if let Some(error) = self.dead_target_short_circuit(&platform_name, chat_id) {
            return Err(error);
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
        for (delivered, chunk) in chunks.iter().enumerate() {
            let result = platform
                .send(chat_id, chunk, None, metadata_value.as_ref())
                .await;
            if !result.success {
                let detail = result.error.as_deref().unwrap_or("unknown error");
                let error = format!("{} rejected the notification: {detail}", platform.id(),);
                self.report_dead_target_outcome(&platform_name, chat_id, Some(detail));
                return Err(if delivered > 0 {
                    partial_error(delivered, chunks.len(), &error)
                } else {
                    error
                });
            }
            if result.message_id.is_some() {
                final_message_id = result.message_id;
            }
        }
        self.report_dead_target_outcome(&platform_name, chat_id, None);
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
        metadata: Option<&Value>,
    ) -> Result<ArtifactDelivery, String> {
        self.upload_artifact_with_metadata(platform_name, chat_id, thread_id, path, metadata)
            .await
    }

    async fn upload_artifacts(
        &self,
        platform_name: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        paths: &[PathBuf],
        metadata: Option<&Value>,
    ) -> Vec<Result<ArtifactDelivery, String>> {
        let platform_name = platform_name.trim().to_ascii_lowercase();
        let chat_id = chat_id.trim();
        if platform_name.is_empty() || chat_id.is_empty() {
            return paths
                .iter()
                .map(|_| Err("upload_artifacts requires a platform and chat_id".to_owned()))
                .collect();
        }
        let platform = match self.platform(&platform_name) {
            Ok(platform) => platform,
            Err(error) => return paths.iter().map(|_| Err(error.clone())).collect(),
        };
        if !platform.capabilities().supports_media {
            let error = format!("platform {platform_name:?} does not support artifact uploads");
            return paths.iter().map(|_| Err(error.clone())).collect();
        }
        let target = {
            let mut target = format!("{platform_name}:{chat_id}");
            if let Some(thread) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
                target.push(':');
                target.push_str(thread);
            }
            target
        };
        let mut results: Vec<Option<Result<ArtifactDelivery, String>>> =
            (0..paths.len()).map(|_| None).collect();
        let mut image_indices: Vec<usize> = Vec::new();
        let mut image_locations: Vec<(String, String)> = Vec::new();
        let mut image_paths: Vec<PathBuf> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
                match std::fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_file() => {}
                    _ => {
                        results[index] = Some(Err(format!(
                            "artifact path is not a regular file: {}",
                            path.display()
                        )));
                        continue;
                    }
                }
                match std::fs::canonicalize(path) {
                    Ok(location) => {
                        image_indices.push(index);
                        image_locations
                            .push((location.to_string_lossy().into_owned(), String::new()));
                        image_paths.push(path.clone());
                    }
                    Err(error) => {
                        results[index] = Some(Err(format!("resolve artifact path: {error}")));
                    }
                }
            }
        }
        let mut batch_metadata = metadata
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(thread) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            batch_metadata
                .entry("thread_id".to_owned())
                .or_insert_with(|| Value::String(thread.to_owned()));
        }
        let batch_metadata = (!batch_metadata.is_empty()).then_some(Value::Object(batch_metadata));
        if !image_locations.is_empty() {
            let sent = platform
                .send_multiple_images(chat_id, &image_locations, batch_metadata.as_ref())
                .await;
            for (position, index) in image_indices.into_iter().enumerate() {
                let path = &image_paths[position];
                let location = image_locations[position].0.clone();
                if sent.success {
                    results[index] = Some(Ok(ArtifactDelivery {
                        target: target.clone(),
                        platform: Some(platform.id().to_string()),
                        chat_id: Some(chat_id.to_owned()),
                        path: location,
                        message_id: sent.message_id.clone(),
                    }));
                } else {
                    results[index] = Some(Err(format!(
                        "{} rejected image batch upload {}: {}",
                        platform.id(),
                        path.display(),
                        sent.error.as_deref().unwrap_or("unknown error")
                    )));
                }
            }
        }
        for (index, path) in paths.iter().enumerate() {
            if results[index].is_some() {
                continue;
            }
            results[index] = Some(
                self.upload_artifact_with_metadata(
                    &platform_name,
                    chat_id,
                    thread_id,
                    path,
                    metadata,
                )
                .await,
            );
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or_else(|| Err("upload was not attempted".to_owned())))
            .collect()
    }

    async fn wake_session(&self, request: KanbanWakeRequest) -> Result<(), String> {
        // Bounded production fallback: no in-process gateway session-admission handle is
        // wired into this bridge yet, so deliver the synthetic wake through the same chat
        // route as a notification (recorded as a documented gap in the parity notes).
        self.send_notification(
            &request.platform,
            &request.chat_id,
            request.thread_id.as_deref(),
            &request.text,
            None,
        )
        .await
        .map(|_| ())
    }
}

impl GatewayMessenger {
    /// Send a user-facing outbound message via the connected platform adapters, applying
    /// `MEDIA:` extraction, caption splitting, chunking, mention validation and upstream-shaped
    /// result/error reporting. Used by the CLI `hermes send` command.
    pub async fn send_outbound(
        &self,
        target: &outbound::ResolvedTarget,
        message: &str,
        options: &outbound::OutboundOptions,
    ) -> outbound::OutboundSendResult {
        let platform_name = target.platform.trim().to_ascii_lowercase();
        let chat_id = target.chat_id.trim();
        let mut result = outbound::OutboundSendResult {
            platform: Some(platform_name.clone()),
            chat_id: Some(chat_id.to_owned()),
            ..outbound::OutboundSendResult::default()
        };
        if platform_name.is_empty() || chat_id.is_empty() {
            result.error = Some("target requires a platform and chat id".to_owned());
            return result;
        }
        if let Some(error) = self.dead_target_short_circuit(&platform_name, chat_id) {
            result.error = Some(error);
            return result;
        }
        let mentions = match outbound::normalize_mentions(&platform_name, &options.mentions) {
            Ok(mentions) => mentions,
            Err(error) => {
                result.error = Some(outbound::sanitize_error_text(&error));
                return result;
            }
        };
        let extraction = outbound::extract_media(message);
        result.media_dropped = extraction.dropped.clone();
        let platform = match self.platform(&platform_name) {
            Ok(platform) => platform,
            Err(error) => {
                result.error = Some(outbound::sanitize_error_text(&error));
                return result;
            }
        };
        let capabilities = platform.capabilities();
        let mut warnings = Vec::new();
        let mut attachments = extraction.attachments;
        if !attachments.is_empty() && !capabilities.supports_media {
            if extraction.cleaned_text.trim().is_empty() {
                result.error = Some(outbound::sanitize_error_text(&format!(
                    "send_message MEDIA delivery is currently only supported for platforms with \
                     native media support; target {platform_name} had only media attachments"
                )));
                return result;
            }
            warnings.push(format!(
                "MEDIA attachments were omitted for {platform_name}; native send_message media \
                 delivery is currently not supported for this platform"
            ));
            attachments.clear();
        }
        if extraction.cleaned_text.trim().is_empty() && attachments.is_empty() {
            result.error = Some(
                "No deliverable text or media remained after processing MEDIA tags".to_owned(),
            );
            return result;
        }
        let (caption, separate_text) = if attachments.is_empty() {
            (None, extraction.cleaned_text.clone())
        } else {
            outbound::media_caption_split(
                &extraction.cleaned_text,
                &attachments,
                outbound::DEFAULT_CAPTION_LIMIT,
            )
        };
        let text_chunks = if separate_text.trim().is_empty() {
            Vec::new()
        } else {
            match capabilities.max_message_length {
                Some(limit) => chunk_markdown_message_with(&separate_text, limit, |part| {
                    capabilities.length_unit.measure(part)
                }),
                None => vec![separate_text],
            }
        };
        let total_chunks = text_chunks.len() + attachments.len();
        let metadata_for = |include_mentions: bool| -> Option<Value> {
            let mut metadata = serde_json::Map::new();
            if let Some(thread) = target
                .thread_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                metadata.insert("thread_id".to_owned(), Value::String(thread.to_owned()));
            }
            if let Some(notify) = options.notify {
                metadata.insert("notify".to_owned(), Value::Bool(notify));
            }
            if let Some(job_id) = options
                .job_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                metadata.insert("job_id".to_owned(), Value::String(job_id.to_owned()));
            }
            if include_mentions && !mentions.is_empty() {
                metadata.insert(
                    "mentions".to_owned(),
                    Value::Array(mentions.iter().cloned().map(Value::String).collect()),
                );
            }
            (!metadata.is_empty()).then_some(Value::Object(metadata))
        };
        let mut delivered = 0usize;
        let mut first_payload = true;
        let mut final_message_id: Option<String> = None;
        for chunk in &text_chunks {
            let metadata = metadata_for(first_payload);
            let sent = platform.send(chat_id, chunk, None, metadata.as_ref()).await;
            if !sent.success {
                let detail =
                    outbound::bounded_send_error(sent.error.as_deref().unwrap_or("unknown error"));
                self.report_dead_target_outcome(&platform_name, chat_id, sent.error.as_deref());
                result.error = Some(outbound::sanitize_error_text(&format!(
                    "Adapter send failed: {detail}"
                )));
                if sent.is_partial_delivery() {
                    result.partial_overflow = true;
                    result.delivered_chunks = sent.delivered_chunks().unwrap_or(delivered);
                    result.total_chunks = sent.total_chunks().unwrap_or(total_chunks);
                } else if delivered > 0 {
                    result.partial_overflow = true;
                    result.delivered_chunks = delivered;
                    result.total_chunks = total_chunks;
                }
                return result;
            }
            first_payload = false;
            delivered += 1;
            if let Some(id) = sent.message_id {
                final_message_id = Some(id);
            }
        }
        for (index, attachment) in attachments.iter().enumerate() {
            let kind = outbound::attachment_kind(
                &attachment.path,
                attachment.is_voice,
                options.force_document || attachment.as_document,
            );
            let media = MediaAttachment {
                kind,
                location: attachment.path.to_string_lossy().into_owned(),
                mime_type: None,
                file_name: attachment
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned),
            };
            let metadata = metadata_for(first_payload);
            let media_caption = if index == 0 { caption.as_deref() } else { None };
            let sent = platform
                .send_media_in(chat_id, &media, media_caption, None, metadata.as_ref())
                .await;
            if !sent.success {
                self.report_dead_target_outcome(&platform_name, chat_id, sent.error.as_deref());
                let detail = outbound::bounded_send_error(
                    sent.error.as_deref().unwrap_or("media send failed"),
                );
                result.error = Some(outbound::sanitize_error_text(&format!(
                    "Adapter media send failed after {index}/{} files: {detail}",
                    attachments.len()
                )));
                if delivered > 0 || index > 0 || sent.is_partial_delivery() {
                    result.partial_overflow = true;
                    result.delivered_chunks = sent.delivered_chunks().unwrap_or(delivered);
                    result.total_chunks = sent.total_chunks().unwrap_or(total_chunks);
                }
                return result;
            }
            first_payload = false;
            delivered += 1;
            result.media_delivered = true;
            if let Some(id) = sent.message_id {
                final_message_id = Some(id);
            }
        }
        result.warnings = warnings;
        if !result.media_dropped.is_empty() {
            result.success = false;
            result.partial_success = true;
            result.error = Some(format!(
                "Delivery incomplete: {} requested MEDIA attachment(s) dropped before delivery \
                 (see media_dropped)",
                result.media_dropped.len()
            ));
            return result;
        }
        result.success = true;
        result.message_id = final_message_id;
        self.report_dead_target_outcome(&platform_name, chat_id, None);
        if target.used_home_channel {
            result.note = Some(format!(
                "Sent to {platform_name} home channel (chat_id: {chat_id})"
            ));
        }
        result
    }

    async fn upload_artifact_with_metadata(
        &self,
        platform_name: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        path: &std::path::Path,
        metadata: Option<&Value>,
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
        let file_metadata = std::fs::symlink_metadata(path)
            .map_err(|_| format!("artifact file is unavailable: {}", path.display()))?;
        if !file_metadata.is_file() {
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
        let mut metadata_value = metadata
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            metadata_value
                .entry("thread_id".to_owned())
                .or_insert_with(|| Value::String(thread_id.to_owned()));
        }
        let metadata_value = (!metadata_value.is_empty()).then_some(Value::Object(metadata_value));
        let result = platform
            .send_media_in(chat_id, &attachment, None, None, metadata_value.as_ref())
            .await;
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

    type MediaCall = (String, MediaAttachment, Option<String>, Option<Value>);

    struct FakePlatform {
        id: PlatformId,
        supports_reactions: bool,
        supports_media: bool,
        fail: bool,
        send_error: Mutex<Option<(String, crate::platform::SendErrorKind)>>,
        send_fail_after: Option<usize>,
        sent: Mutex<Vec<(String, String, Option<Value>)>>,
        media_calls: Mutex<Vec<MediaCall>>,
        reactions: Mutex<Vec<(String, String, String)>>,
        removed: Mutex<Vec<(String, String, String)>>,
    }

    impl FakePlatform {
        fn new(id: &str, supports_reactions: bool) -> Self {
            Self {
                id: PlatformId::new(id),
                supports_reactions,
                supports_media: true,
                fail: false,
                send_error: Mutex::new(None),
                send_fail_after: None,
                sent: Mutex::default(),
                media_calls: Mutex::default(),
                reactions: Mutex::default(),
                removed: Mutex::default(),
            }
        }

        fn text_only(mut self) -> Self {
            self.supports_media = false;
            self
        }

        fn with_send_failure(mut self, error: &str, kind: crate::platform::SendErrorKind) -> Self {
            self.send_error = Mutex::new(Some((error.to_owned(), kind)));
            self
        }

        fn with_send_fail_after(mut self, after: usize) -> Self {
            self.send_fail_after = Some(after);
            self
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
                supports_media: self.supports_media,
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
            if let Some((error, kind)) = self.send_error.lock().unwrap().clone() {
                return SendResult::failed(error, kind);
            }
            if let Some(limit) = self.send_fail_after
                && self.sent.lock().unwrap().len() >= limit
            {
                return SendResult::failed(
                    "503 Service Unavailable",
                    crate::platform::SendErrorKind::Transient,
                );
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
        async fn send_media_in(
            &self,
            chat_id: &str,
            media: &MediaAttachment,
            caption: Option<&str>,
            _reply_to: Option<&str>,
            metadata: Option<&Value>,
        ) -> SendResult {
            if self.fail {
                return SendResult::failed("blocked", crate::platform::SendErrorKind::Forbidden);
            }
            if let Some((error, kind)) = self.send_error.lock().unwrap().clone() {
                return SendResult::failed(error, kind);
            }
            self.media_calls.lock().unwrap().push((
                chat_id.to_owned(),
                media.clone(),
                caption.map(str::to_owned),
                metadata.cloned(),
            ));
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

    #[tokio::test]
    async fn outbound_send_extracts_media_caption_mentions_and_thread_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("shot.png");
        std::fs::write(&image, b"png").unwrap();
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        let target = outbound::ResolvedTarget {
            platform: "telegram".into(),
            chat_id: "42".into(),
            thread_id: Some("7".into()),
            used_home_channel: false,
        };
        let options = outbound::OutboundOptions {
            notify: Some(false),
            ..outbound::OutboundOptions::default()
        };
        let message = format!("caption text [[as_document]] MEDIA:{}", image.display());
        let result = messenger.send_outbound(&target, &message, &options).await;
        assert!(result.success, "{result:?}");
        assert!(result.media_delivered);
        assert_eq!(result.message_id.as_deref(), Some("m-media"));
        assert!(fake.sent.lock().unwrap().is_empty());
        {
            let media = fake.media_calls.lock().unwrap();
            assert_eq!(media.len(), 1);
            assert_eq!(media[0].0, "42");
            assert_eq!(media[0].1.kind, MessageType::Document);
            assert_eq!(media[0].2.as_deref(), Some("caption text"));
            let metadata = media[0].3.as_ref().unwrap();
            assert_eq!(metadata["thread_id"], "7");
            assert_eq!(metadata["notify"], false);
        }

        // Multi-file send delivers text first with mentions only on the first payload.
        let second = directory.path().join("clip.mp4");
        std::fs::write(&second, b"video").unwrap();
        let fake2 = Arc::new(FakePlatform::new("whatsapp", true));
        let messenger2 = GatewayMessenger::new();
        messenger2.register(fake2.clone());
        let target2 = outbound::ResolvedTarget {
            platform: "whatsapp".into(),
            chat_id: "15550001111".into(),
            thread_id: None,
            used_home_channel: false,
        };
        let options2 = outbound::OutboundOptions {
            mentions: vec!["15550000001".into()],
            ..outbound::OutboundOptions::default()
        };
        let message2 = format!(
            "long enough caption to send separately MEDIA:{} MEDIA:{}",
            image.display(),
            second.display()
        );
        let result2 = messenger2
            .send_outbound(&target2, &message2, &options2)
            .await;
        assert!(result2.success, "{result2:?}");
        let sent = fake2.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].2.as_ref().unwrap()["mentions"],
            serde_json::json!(["15550000001@s.whatsapp.net"])
        );
        let media_calls = fake2.media_calls.lock().unwrap();
        assert_eq!(media_calls.len(), 2);
        assert!(
            media_calls[0]
                .3
                .as_ref()
                .is_none_or(|meta| meta.get("mentions").is_none())
        );
        assert!(
            media_calls[1]
                .3
                .as_ref()
                .is_none_or(|meta| meta.get("mentions").is_none())
        );
    }

    #[tokio::test]
    async fn outbound_send_marks_partial_delivery_and_omits_unsupported_media() {
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true).with_send_fail_after(1));
        messenger.register(fake.clone());
        let target = outbound::ResolvedTarget {
            platform: "telegram".into(),
            chat_id: "42".into(),
            thread_id: None,
            used_home_channel: true,
        };
        let long = "word ".repeat(600);
        let result = messenger
            .send_outbound(&target, &long, &outbound::OutboundOptions::default())
            .await;
        assert!(!result.success);
        assert!(result.partial_overflow);
        assert_eq!(result.delivered_chunks, 1);
        assert!(result.total_chunks >= 2);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("Adapter send failed")
        );
        let json = result.to_json();
        assert_eq!(json["partial_overflow"], serde_json::json!(true));
        assert_eq!(json["delivered_chunks"], serde_json::json!(1));

        // Media-only send to a text-only platform is an explicit failure, not silence.
        let unsupported = FakePlatform::new("sms", false).text_only();
        let messenger = GatewayMessenger::new();
        messenger.register(Arc::new(unsupported));
        let target = outbound::ResolvedTarget {
            platform: "sms".into(),
            chat_id: "+15551234567".into(),
            thread_id: None,
            used_home_channel: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.pdf");
        std::fs::write(&file, b"pdf").unwrap();
        let result = messenger
            .send_outbound(
                &target,
                &format!("MEDIA:{}", file.display()),
                &outbound::OutboundOptions::default(),
            )
            .await;
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("only media attachments")
        );
    }

    #[tokio::test]
    async fn cron_delivery_shares_metadata_with_media_and_handles_dead_targets() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.txt");
        std::fs::write(&file, b"body").unwrap();
        let registry = Arc::new(DeadTargetRegistry::in_memory());
        let messenger = GatewayMessenger::new().with_dead_targets(registry.clone());
        let fake = Arc::new(FakePlatform::new("telegram", true).with_send_failure(
            "Forbidden: bot was blocked by the user",
            crate::platform::SendErrorKind::Forbidden,
        ));
        messenger.register(fake.clone());
        let target = DeliveryTarget::parse("telegram:42:7", None, |name| name == "telegram");
        let failed = messenger
            .send_cron_delivery_for_job(
                &target,
                "report",
                std::slice::from_ref(&file),
                false,
                Some("job-1"),
            )
            .await;
        assert!(!failed.success);
        assert!(registry.is_dead("telegram", Some("42")));
        // A second attempt short-circuits before touching the platform.
        let skipped = messenger
            .send_cron_delivery_for_job(
                &target,
                "report",
                std::slice::from_ref(&file),
                false,
                Some("job-1"),
            )
            .await;
        assert!(!skipped.success);
        assert_eq!(skipped.error.as_deref(), Some(DEAD_TARGET_ERROR));
        assert_eq!(fake.sent.lock().unwrap().len(), 0);

        // Successful delivery records media metadata; a fresh target is not marked dead.
        let target2 = DeliveryTarget::parse("telegram:43:7", None, |name| name == "telegram");
        let healthy_messenger = GatewayMessenger::new().with_dead_targets(registry.clone());
        let healthy = Arc::new(FakePlatform::new("telegram", true));
        healthy_messenger.register(healthy.clone());
        let some = healthy_messenger
            .send_cron_delivery_for_job(
                &target2,
                "report",
                std::slice::from_ref(&file),
                false,
                Some("job-1"),
            )
            .await;
        assert!(some.success, "{some:?}");
        assert!(!registry.is_dead("telegram", Some("43")));
        let sent = healthy.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].2.as_ref().unwrap(),
            &serde_json::json!({"job_id": "job-1", "thread_id": "7", "notify": false})
        );
        drop(sent);
        let media = healthy.media_calls.lock().unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(
            media[0].3.as_ref().unwrap(),
            &serde_json::json!({"job_id": "job-1", "thread_id": "7", "notify": false})
        );
    }

    #[tokio::test]
    async fn direct_messenger_sends_short_circuit_dead_targets_and_mark_forbidden() {
        let registry = Arc::new(DeadTargetRegistry::in_memory());
        let messenger = GatewayMessenger::new().with_dead_targets(registry.clone());
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        assert!(registry.mark_dead("telegram", Some("42"), "forbidden: blocked"));
        let error = messenger
            .send_agent_message("telegram:42", "hello", true)
            .await
            .unwrap_err();
        assert_eq!(error, DEAD_TARGET_ERROR);
        assert!(fake.sent.lock().unwrap().is_empty());
        let error = messenger
            .send_notification("telegram", "42", None, "hi", None)
            .await
            .unwrap_err();
        assert_eq!(error, DEAD_TARGET_ERROR);
        registry.clear("telegram", Some("42"));
        assert!(
            messenger
                .send_agent_message("telegram:42", "hello again", true)
                .await
                .is_ok()
        );
        assert_eq!(fake.sent.lock().unwrap().len(), 1);

        let failing_registry = Arc::new(DeadTargetRegistry::in_memory());
        let failing_messenger = GatewayMessenger::new().with_dead_targets(failing_registry.clone());
        let forbidden = Arc::new(FakePlatform::new("telegram", true).with_send_failure(
            "Forbidden: bot was blocked by the user",
            crate::platform::SendErrorKind::Forbidden,
        ));
        failing_messenger.register(forbidden.clone());
        let error = failing_messenger
            .send_agent_message("telegram:77", "hello", true)
            .await
            .unwrap_err();
        assert!(error.contains("Forbidden"));
        assert!(failing_registry.is_dead("telegram", Some("77")));
        let short_circuited = failing_messenger
            .send_agent_message("telegram:77", "again", true)
            .await
            .unwrap_err();
        assert_eq!(short_circuited, DEAD_TARGET_ERROR);
    }

    #[tokio::test]
    async fn cron_delivery_silence_filter_and_partial_chunk_error() {
        let messenger = GatewayMessenger::new();
        let fake = Arc::new(FakePlatform::new("telegram", true));
        messenger.register(fake.clone());
        let target = DeliveryTarget::parse("telegram:42", None, |name| name == "telegram");
        let filtered = messenger
            .send_cron_delivery_for_job(&target, "*(silent)*", &[], true, None)
            .await;
        assert!(filtered.success);
        assert!(fake.sent.lock().unwrap().is_empty());
        // Cron artifacts carrying job_id are exempt.
        let cron = messenger
            .send_cron_delivery_for_job(&target, "*(silent)*", &[], true, Some("job-1"))
            .await;
        assert!(cron.success);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);

        let messenger = GatewayMessenger::new();
        let failing = Arc::new(FakePlatform::new("telegram", true).with_send_fail_after(1));
        messenger.register(failing.clone());
        let long = "word ".repeat(600);
        let result = messenger
            .send_cron_delivery_for_job(&target, &long, &[], true, Some("job-1"))
            .await;
        assert!(!result.success);
        let error = result.error.as_deref().unwrap();
        assert!(error.starts_with(PARTIAL_DELIVERY_PREFIX), "{error}");
        assert!(error.contains("delivered 1/"));
    }
}
