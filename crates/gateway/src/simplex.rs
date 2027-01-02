//! SimpleX Chat adapter, ported from upstream `plugins/platforms/simplex/adapter.py`.
//!
//! Connects to a local `simplex-chat` daemon over its JSON WebSocket API: commands out
//! (`corrId` + `cmd`), events in (`resp`), correlation replies, contact-request auto-accept,
//! authorized `/freceive` XFTP downloads for direct/group senders, deferred voice-note
//! transfers (`rcvFileComplete`), direct/group inbound normalization and structured `/_send`
//! outbound text/voice/file/image payloads. Disconnect/reconnect is bounded through the
//! platform lifecycle; text debounce batching, image thumbnail conversion and group directory
//! metadata remain documented gaps (noted in the parity docs).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::platform_support::{extra_bool, extra_text, parse_csv};
use crate::registry::{PlatformEntry, PlatformSource};

pub const MAX_MESSAGE_LENGTH: usize = 8000;
pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:5225";
const CORR_PREFIX: &str = "hermes-";
const MAX_PENDING_CORR: usize = 200;
const IMAGE_EXTS: [&str; 5] = [".jpg", ".jpeg", ".png", ".gif", ".webp"];
const AUDIO_EXTS: [&str; 6] = [".mp3", ".wav", ".ogg", ".m4a", ".aac", ".opus"];
const VOICE_TAG_EXTS: [&str; 5] = [".ogg", ".mp3", ".wav", ".m4a", ".opus"];
const TEXT_BEARING_TYPES: [&str; 6] = ["text", "file", "image", "voice", "link", "video"];

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("SIMPLEX_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("SIMPLEX_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

#[derive(Debug, Clone)]
pub struct SimplexConfig {
    pub ws_url: String,
    pub auto_accept: bool,
    pub group_allowed: Vec<String>,
    pub max_message_length: usize,
    pub command_timeout_ms: u64,
    pub allowed_users: Vec<String>,
    pub allow_all_users: bool,
}

impl Default for SimplexConfig {
    fn default() -> Self {
        Self {
            ws_url: DEFAULT_WS_URL.to_owned(),
            auto_accept: true,
            group_allowed: Vec::new(),
            max_message_length: MAX_MESSAGE_LENGTH,
            command_timeout_ms: 30_000,
            allowed_users: Vec::new(),
            allow_all_users: false,
        }
    }
}

impl SimplexConfig {
    pub fn from_extra(
        extra: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let mut auto_accept = extra_bool(
            extra,
            "auto_accept",
            "SIMPLEX_AUTO_ACCEPT",
            defaults.auto_accept,
            env,
        );
        if let Some(raw) = env("SIMPLEX_AUTO_ACCEPT")
            && extra.get("auto_accept").is_none()
        {
            let lower = raw.trim().to_ascii_lowercase();
            auto_accept = !matches!(lower.as_str(), "0" | "false" | "no" | "");
        }
        let group_allowed = if let Some(value) = extra.get("group_allowed") {
            match value {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect(),
                Value::String(text) => parse_csv(text),
                _ => Vec::new(),
            }
        } else {
            env("SIMPLEX_GROUP_ALLOWED")
                .map(|value| parse_csv(&value))
                .unwrap_or_default()
        };
        Self {
            ws_url: extra_text(extra, "ws_url", "SIMPLEX_WS_URL", env)
                .unwrap_or_else(|| defaults.ws_url.clone())
                .trim_end_matches('/')
                .to_owned(),
            auto_accept,
            group_allowed,
            max_message_length: extra_text(
                extra,
                "max_message_length",
                "SIMPLEX_MAX_MESSAGE_LENGTH",
                env,
            )
            .and_then(|raw| raw.parse::<usize>().ok())
            .map_or(defaults.max_message_length, |value| value.max(1)),
            command_timeout_ms: extra_text(
                extra,
                "command_timeout_ms",
                "SIMPLEX_COMMAND_TIMEOUT_MS",
                env,
            )
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(defaults.command_timeout_ms),
            allowed_users: crate::platform_support::extra_list(
                extra,
                "allowed_users",
                "SIMPLEX_ALLOWED_USERS",
                env,
            ),
            allow_all_users: extra_bool(
                extra,
                "allow_all_users",
                "SIMPLEX_ALLOW_ALL_USERS",
                false,
                env,
            ),
        }
    }

    pub fn configured(&self) -> bool {
        !self.ws_url.trim().is_empty()
    }
}

pub fn parse_comma_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn is_audio_ext(ext: &str) -> bool {
    AUDIO_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn mime_for_ext(ext: &str) -> String {
    if is_image_ext(ext) {
        return format!("image/{}", ext.trim_start_matches('.').to_ascii_lowercase());
    }
    if is_audio_ext(ext) {
        return format!("audio/{}", ext.trim_start_matches('.').to_ascii_lowercase());
    }
    "application/octet-stream".to_owned()
}

fn path_ext(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default()
}

pub fn display_name(object: &Value, profile_key: &str, fallback: &str) -> String {
    if let Some(name) = object
        .get("localDisplayName")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    if let Some(name) = object
        .get(profile_key)
        .and_then(|profile| profile.get("displayName"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    fallback.to_owned()
}

/// Structured `/_send` command addressing a contact by ID or a group by ID.
pub fn send_cmd(chat_id: &str, items: &[Value]) -> String {
    let target = if let Some(group) = chat_id.strip_prefix("group:") {
        format!("#{group}")
    } else {
        format!("@{chat_id}")
    };
    format!(
        "/_send {target} json {}",
        serde_json::to_string(items).unwrap_or_else(|_| "[]".to_owned())
    )
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

struct SimplexInner {
    config: SimplexConfig,
    authz: AuthzNames,
    connected: AtomicBool,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    write_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending_responses: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    pending_corr_ids: Mutex<HashSet<String>>,
    pending_file_transfers: Mutex<HashMap<i64, Value>>,
    corr_counter: AtomicU64,
}

pub struct SimplexPlatform {
    inner: Arc<SimplexInner>,
}

impl SimplexPlatform {
    pub fn new(config: SimplexConfig) -> Self {
        Self {
            inner: Arc::new(SimplexInner {
                config,
                authz: authz_names(),
                connected: AtomicBool::new(false),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                write_tx: Mutex::default(),
                pending_responses: Mutex::default(),
                pending_corr_ids: Mutex::default(),
                pending_file_transfers: Mutex::default(),
                corr_counter: AtomicU64::new(0),
            }),
        }
    }

    pub fn config(&self) -> &SimplexConfig {
        &self.inner.config
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    fn make_corr_id(&self) -> String {
        let counter = self.inner.corr_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let corr_id = format!(
            "{CORR_PREFIX}{counter}-{}",
            crate::platform_support::now_millis()
        );
        let mut pending = self
            .inner
            .pending_corr_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.insert(corr_id.clone());
        while pending.len() > MAX_PENDING_CORR {
            if let Some(oldest) = pending.iter().next().cloned() {
                pending.remove(&oldest);
            }
        }
        corr_id
    }

    fn send_ws(&self, payload: Value) {
        let text = payload.to_string();
        if let Some(sender) = self
            .inner
            .write_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            let _ = sender.send(text);
        }
    }

    async fn send_command(&self, command: &str) -> Option<Value> {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return None;
        }
        let corr_id = self.make_corr_id();
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending_responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(corr_id.clone(), tx);
        self.send_ws(json!({"corrId": corr_id, "cmd": command}));
        let timeout = Duration::from_millis(self.inner.config.command_timeout_ms);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => Some(resp),
            _ => {
                self.inner
                    .pending_responses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&corr_id);
                None
            }
        }
    }

    fn sender_authorized(&self, sender_id: &str, chat_type: ChatType, chat_id: &str) -> bool {
        if self.inner.config.allow_all_users
            || self
                .inner
                .config
                .allowed_users
                .iter()
                .any(|entry| entry == "*" || entry == sender_id)
        {
            return true;
        }
        // A configured non-empty allowlist is authoritative and fails closed when the sender is
        // not listed, matching the adapter's explicit-True media-fetch gate.
        if !self.inner.config.allowed_users.is_empty() {
            return false;
        }
        let mut source = SessionSource::new(PlatformId::new("simplex"), chat_id.to_owned());
        source.chat_type = chat_type;
        source.user_id = Some(sender_id.to_owned());
        let env = |name: &str| hermes_config::credentials::get(name);
        is_authorized(&source, &self.inner.authz, None, &env)
    }

    fn group_allowed(&self, group_id: &str) -> bool {
        self.inner
            .config
            .group_allowed
            .iter()
            .any(|entry| entry == "*" || entry == group_id)
    }

    fn may_receive_file(&self, chat_item: &Value) -> bool {
        let chat_info = chat_item.get("chatInfo").cloned().unwrap_or(Value::Null);
        match chat_info.get("type").and_then(Value::as_str) {
            Some("direct") => {
                let contact_id = value_text(
                    chat_info
                        .get("contact")
                        .and_then(|contact| contact.get("contactId")),
                );
                self.sender_authorized(&contact_id, ChatType::Dm, &contact_id)
            }
            Some("group") => {
                let group_id = value_text(
                    chat_info
                        .get("groupInfo")
                        .and_then(|info| info.get("groupId")),
                );
                if !self.group_allowed(&group_id) {
                    return false;
                }
                let sender_id = value_text(
                    chat_item
                        .get("chatItem")
                        .and_then(|item| item.get("chatDir"))
                        .and_then(|dir| dir.get("groupMember"))
                        .and_then(|member| member.get("memberId")),
                );
                self.sender_authorized(&sender_id, ChatType::Group, &format!("group:{group_id}"))
            }
            _ => false,
        }
    }

    async fn handle_event(&self, event: Value) {
        let resp = event
            .get("resp")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| event.clone());
        let corr_id = event.get("corrId").and_then(Value::as_str).unwrap_or("");
        if !corr_id.is_empty() {
            let waiter = self
                .inner
                .pending_responses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(corr_id);
            if let Some(waiter) = waiter {
                let _ = waiter.send(resp);
                return;
            }
            if corr_id.starts_with(CORR_PREFIX) {
                self.inner
                    .pending_corr_ids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(corr_id);
                return;
            }
        }
        let resp_type = resp
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| event.get("type").and_then(Value::as_str))
            .unwrap_or("");
        match resp_type {
            "contactRequest" => self.handle_contact_request(&resp).await,
            "rcvFileDescrReady" => self.handle_rcv_file_descr_ready(&resp).await,
            "newChatItems" => {
                let items = resp
                    .get("chatItems")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for item in items {
                    self.handle_chat_item(&item).await;
                }
            }
            "newChatItem" => self.handle_chat_item(&resp).await,
            "rcvFileComplete" => self.handle_rcv_file_complete(&resp).await,
            _ => {}
        }
    }

    async fn handle_contact_request(&self, resp: &Value) {
        if !self.inner.config.auto_accept {
            return;
        }
        let Some(id) = resp
            .get("contactRequest")
            .and_then(|request| request.get("contactRequestId"))
        else {
            return;
        };
        let id_text = id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string());
        self.send_ws(json!({"corrId": self.make_corr_id(), "cmd": format!("/accept {id_text}")}));
    }

    async fn handle_rcv_file_descr_ready(&self, resp: &Value) {
        let Some(file_id) = resp
            .get("rcvFileTransfer")
            .and_then(|transfer| transfer.get("fileId"))
        else {
            return;
        };
        let chat_item = resp.get("chatItem").cloned().unwrap_or(Value::Null);
        if !self.may_receive_file(&chat_item) {
            return;
        }
        let id_text = file_id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| file_id.to_string());
        self.send_ws(json!({"corrId": self.make_corr_id(), "cmd": format!("/freceive {id_text}")}));
    }

    async fn handle_rcv_file_complete(&self, resp: &Value) {
        let chat_item_data = resp
            .get("chatItem")
            .and_then(|item| item.get("chatItem"))
            .cloned()
            .unwrap_or(Value::Null);
        let file_info = chat_item_data.get("file").cloned().unwrap_or(Value::Null);
        let Some(file_id) = file_info.get("fileId").and_then(Value::as_i64) else {
            return;
        };
        let Some(mut pending) = self
            .inner
            .pending_file_transfers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&file_id)
        else {
            return;
        };
        let Some(file_path) = file_info
            .get("fileSource")
            .and_then(|source| source.get("filePath"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            return;
        };
        if let Some(item) = pending.get_mut("chatItem") {
            if !item.get("file").is_some_and(Value::is_object) {
                item["file"] = json!({});
            }
            item["file"]["fileSource"] = json!({"filePath": file_path});
        }
        self.handle_chat_item(&pending).await;
    }

    async fn handle_chat_item(&self, chat_item: &Value) {
        let chat_info = chat_item.get("chatInfo").cloned().unwrap_or(Value::Null);
        let chat_item_data = chat_item.get("chatItem").cloned().unwrap_or(Value::Null);
        let chat_type = chat_info.get("type").and_then(Value::as_str).unwrap_or("");
        let content = chat_item_data
            .get("content")
            .cloned()
            .unwrap_or(Value::Null);
        let msg_content = content.get("msgContent").cloned().unwrap_or(Value::Null);
        let chat_dir = chat_item_data
            .get("chatDir")
            .cloned()
            .unwrap_or(Value::Null);
        let direction = chat_dir.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(direction, "directSnd" | "groupSnd") {
            return;
        }
        if content.get("type").and_then(Value::as_str) != Some("rcvMsgContent") {
            return;
        }
        let msg_type_str = msg_content
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut text = if TEXT_BEARING_TYPES.contains(&msg_type_str) {
            msg_content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        };
        if text.is_empty() && !matches!(msg_type_str, "image" | "file" | "voice") {
            return;
        }
        let (chat_id, sender_id, sender_name, chat_name, is_group) = if chat_type == "direct" {
            let contact = chat_info.get("contact").cloned().unwrap_or(Value::Null);
            let contact_id = contact
                .get("contactId")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let name = display_name(&contact, "profile", &contact_id);
            (contact_id.clone(), contact_id, name.clone(), name, false)
        } else if chat_type == "group" {
            let group_info = chat_info.get("groupInfo").cloned().unwrap_or(Value::Null);
            let group_id = group_info
                .get("groupId")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let chat_id = format!("group:{group_id}");
            let member = chat_dir.get("groupMember").cloned().unwrap_or(Value::Null);
            let member_id = member
                .get("memberId")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let sender_name = display_name(&member, "memberProfile", &member_id);
            let chat_name = display_name(&group_info, "groupProfile", &chat_id);
            if self.inner.config.group_allowed.is_empty() || !self.group_allowed(&group_id) {
                return;
            }
            (chat_id, member_id, sender_name, chat_name, true)
        } else {
            return;
        };
        if sender_id.is_empty() {
            return;
        }
        let mut media = Vec::new();
        if let Some(file_info) = chat_item_data.get("file").filter(|value| value.is_object()) {
            let file_path = file_info
                .get("fileSource")
                .and_then(|source| source.get("filePath"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let file_id = file_info.get("fileId").and_then(Value::as_i64);
            let mut ext = file_path.as_deref().map(path_ext).unwrap_or_default();
            if ext.is_empty()
                && let Some(name) = file_info.get("fileName").and_then(Value::as_str)
            {
                ext = path_ext(name);
            }
            if file_path.is_none()
                && is_audio_ext(&ext)
                && let Some(file_id) = file_id
                && self.may_receive_file(chat_item)
            {
                self.inner
                    .pending_file_transfers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(file_id, chat_item.clone());
                self.send_ws(json!({
                    "corrId": self.make_corr_id(),
                    "cmd": format!("/freceive {file_id}")
                }));
                return;
            }
            if let Some(path) = file_path {
                let mime = mime_for_ext(&ext);
                let kind = if mime.starts_with("audio/") {
                    MessageType::Voice
                } else if mime.starts_with("image/") {
                    MessageType::Photo
                } else {
                    MessageType::Document
                };
                media.push(MediaAttachment {
                    kind,
                    location: path,
                    mime_type: Some(mime),
                    file_name: file_info
                        .get("fileName")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
        let message_type = if let Some(first) = media.first() {
            if media.iter().any(|item| item.kind == MessageType::Voice) {
                MessageType::Voice
            } else if media.iter().any(|item| item.kind == MessageType::Photo) {
                MessageType::Photo
            } else {
                first.kind
            }
        } else {
            MessageType::Text
        };
        let mut source = SessionSource::new(PlatformId::new("simplex"), chat_id.clone());
        source.chat_type = if is_group {
            ChatType::Group
        } else {
            ChatType::Dm
        };
        source.chat_name = Some(chat_name);
        source.user_id = Some(sender_id.clone());
        source.user_name = Some(if sender_name.is_empty() {
            sender_id
        } else {
            sender_name
        });
        let meta = chat_item_data.get("meta").cloned().unwrap_or(Value::Null);
        let timestamp = meta
            .get("itemTs")
            .or_else(|| meta.get("createdAt"))
            .and_then(Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|value| value.timestamp_millis() as f64 / 1000.0);
        if text.is_empty() && media.is_empty() {
            text.clear();
        }
        let mut event = MessageEvent {
            text,
            message_type,
            source,
            message_id: None,
            media,
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp,
            admission_seq: None,
        };
        if event.text.starts_with('/') {
            event.message_type = MessageType::Command;
        }
        let sender = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sender) = sender {
            let _ = sender.send(event).await;
        }
    }

    async fn send_items(&self, chat_id: &str, items: &[Value], error: &str) -> SendResult {
        let command = send_cmd(chat_id, items);
        if self.send_command(&command).await.is_some() {
            SendResult::ok(None)
        } else {
            SendResult::failed(error, SendErrorKind::Transient)
        }
    }

    pub async fn list_channels(&self) -> Option<Vec<Value>> {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return None;
        }
        let contacts = self.send_command("/contacts").await?;
        let mut channels = Vec::new();
        for contact in contacts
            .get("contacts")
            .and_then(Value::as_array)
            .unwrap_or(&vec![])
        {
            let contact_id = contact.get("contactId").and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
            let name = display_name(contact, "profile", "");
            if contact_id.is_none() && name.is_empty() {
                continue;
            }
            let label = if name.is_empty() {
                contact_id.unwrap_or_default()
            } else {
                name
            };
            channels.push(json!({"id": label, "name": label, "type": "dm"}));
        }
        if let Some(groups) = self.send_command("/groups").await {
            for group in groups
                .get("groups")
                .and_then(Value::as_array)
                .unwrap_or(&vec![])
            {
                let group = if group.is_array() {
                    group
                        .get(0)
                        .and_then(Value::as_array)
                        .and_then(|pair| pair.first())
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    group.clone()
                };
                let Some(group_id) = group.get("groupId").and_then(|value| match value {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                }) else {
                    continue;
                };
                let name = display_name(&group, "groupProfile", &group_id);
                channels.push(
                    json!({"id": format!("group:{group_id}"), "name": name, "type": "group"}),
                );
            }
        }
        Some(channels)
    }
}

#[async_trait]
impl Platform for SimplexPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("simplex")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn list_channels(&self) -> Option<Vec<crate::channel_directory::ChannelEntry>> {
        let raw = SimplexPlatform::list_channels(self).await?;
        Some(crate::channel_directory::channels_from_values(&raw))
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            eprintln!("[simplex] SIMPLEX_WS_URL is required");
            return Ok(false);
        }
        let (stream, _response) =
            match tokio_tungstenite::connect_async(&self.inner.config.ws_url).await {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!(
                        "[simplex] cannot reach daemon at {}: {error}",
                        self.inner.config.ws_url
                    );
                    return Ok(false);
                }
            };
        let (mut sink, mut source) = stream.split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        self.inner.connected.store(true, Ordering::SeqCst);
        *self
            .inner
            .write_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(write_tx);
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    outgoing = write_rx.recv() => match outgoing {
                        Some(text) => {
                            if sink.send(WsMessage::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    incoming = source.next() => match incoming {
                        Some(Ok(WsMessage::Text(text))) => {
                            if let Ok(event) = serde_json::from_str::<Value>(&text) {
                                let platform = SimplexPlatform { inner: inner.clone() };
                                platform.handle_event(event).await;
                            }
                        }
                        Some(Ok(WsMessage::Binary(bytes))) => {
                            if let Ok(event) = serde_json::from_slice::<Value>(&bytes) {
                                let platform = SimplexPlatform { inner: inner.clone() };
                                platform.handle_event(event).await;
                            }
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            let _ = sink.send(WsMessage::Pong(payload)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None => break,
                        Some(Err(_)) => break,
                        _ => {}
                    },
                }
            }
            inner.connected.store(false, Ordering::SeqCst);
        });
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        self.inner.connected.store(false, Ordering::SeqCst);
        if let Some(stop) = self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        self.inner
            .write_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.inner
            .pending_responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.inner
            .pending_file_transfers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbound);
        shutdown.cancelled().await;
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return SendResult::failed("SimpleX not connected", SendErrorKind::Transient);
        }
        let media_paths: Vec<String> = regex::Regex::new(r"MEDIA:(\S+)")
            .unwrap()
            .captures_iter(content)
            .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
            .collect();
        let text = if media_paths.is_empty() {
            content.to_owned()
        } else {
            regex::Regex::new(r"MEDIA:\S+")
                .unwrap()
                .replace_all(content, "")
                .trim()
                .to_owned()
        };
        if !text.is_empty() {
            let command = send_cmd(
                chat_id,
                &[json!({"msgContent": {"type": "text", "text": text}})],
            );
            self.send_ws(json!({"corrId": self.make_corr_id(), "cmd": command}));
        }
        for path in media_paths {
            let ext = path_ext(&path);
            let result = if VOICE_TAG_EXTS.contains(&ext.as_str()) {
                self.send_voice(chat_id, &path, None, 0).await
            } else {
                self.send_document(chat_id, &path, None).await
            };
            if !result.success {
                return result;
            }
        }
        SendResult::ok(None)
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        let path = media.location.as_str();
        if !Path::new(path).is_file() {
            return SendResult::failed("File not found", SendErrorKind::NotFound);
        }
        match media.kind {
            MessageType::Voice | MessageType::Audio => {
                self.send_voice(chat_id, path, caption, 0).await
            }
            MessageType::Photo => {
                let item = json!({
                    "filePath": path,
                    "msgContent": {"type": "image", "image": "", "text": caption.unwrap_or("")}
                });
                self.send_items(chat_id, &[item], "Failed to send image")
                    .await
            }
            _ => self.send_document(chat_id, path, caption).await,
        }
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let is_group = chat_id.starts_with("group:");
        json!({
            "chat_id": chat_id,
            "type": if is_group { "group" } else { "dm" },
            "name": if is_group { &chat_id[6..] } else { chat_id },
        })
    }
}

impl SimplexPlatform {
    pub async fn send_document(
        &self,
        chat_id: &str,
        path: &str,
        caption: Option<&str>,
    ) -> SendResult {
        if !Path::new(path).is_file() {
            return SendResult::failed("File not found", SendErrorKind::NotFound);
        }
        let item = json!({"filePath": path, "msgContent": {"type": "file", "text": caption.unwrap_or("")}});
        self.send_items(chat_id, &[item], "Failed to send document")
            .await
    }

    pub async fn send_voice(
        &self,
        chat_id: &str,
        path: &str,
        caption: Option<&str>,
        duration: u64,
    ) -> SendResult {
        if !Path::new(path).is_file() {
            return SendResult::failed("Voice file not found", SendErrorKind::NotFound);
        }
        let item = json!({
            "msgContent": {"type": "voice", "text": caption.unwrap_or(""), "duration": duration},
            "fileSource": {"filePath": path}
        });
        self.send_items(chat_id, &[item], "Failed to send voice message")
            .await
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "simplex",
        "SimpleX Chat",
        PlatformSource::Builtin,
        &["SIMPLEX_WS_URL"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = SimplexConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[simplex] ws_url is required");
                return None;
            }
            Some(Box::new(SimplexPlatform::new(parsed)) as Box<dyn Platform>)
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
