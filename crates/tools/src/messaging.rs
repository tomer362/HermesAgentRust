//! Agent-to-agent messaging and platform reaction tools.
//!
//! Upstream registers `message_agent` only inside a Bot-Mode "Bot Chat" session and
//! `react_to_message` in `desktop_ui`. This port keeps both as explicit tools in the
//! `messaging` toolset, backed by a [`PlatformMessenger`] adapter installed by the gateway.
//! Both tools fail closed: without a live bridge, without an allowlisted target, or when a
//! platform adapter rejects/does not support the operation, they return a structured error
//! and never fall back to a shell-out or a different chat.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

pub const MESSAGE_AGENT_TOOL: &str = "message_agent";
pub const REACT_TO_MESSAGE_TOOL: &str = "react_to_message";
pub const FAN_OUT_MAX: usize = 8;
pub const MESSAGE_MAX_CHARS: usize = 16000;
pub const EMOJI_MAX_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDelivery {
    pub target: String,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub message_id: Option<String>,
}

/// Receipt for a notifier artifact upload through a platform bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactDelivery {
    pub target: String,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub path: String,
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionReceipt {
    pub platform: String,
    pub chat_id: String,
    pub message_id: String,
    pub emoji: String,
    pub removed: bool,
}

/// Bridge to the gateway's platform adapters/router. Implementations enforce their own
/// outbound allowlist/authz and capability checks; the tools enforce a second allowlist gate.
#[async_trait]
pub trait PlatformMessenger: Send + Sync {
    async fn send_agent_message(
        &self,
        target: &str,
        body: &str,
        expects_reply: bool,
    ) -> Result<AgentDelivery, String>;

    async fn react(
        &self,
        platform: &str,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<ReactionReceipt, String>;

    /// Kanban notifier passive ping hook. Defaults to `send_agent_message` with a
    /// `<platform>:<chat_id>[:<thread_id>]` target; gateway bridges override it to
    /// pass delivery metadata (thread ids, topic anchors) through directly.
    async fn send_notification(
        &self,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        body: &str,
        _metadata: Option<&Value>,
    ) -> Result<AgentDelivery, String> {
        let mut target = format!("{}:{}", platform.trim(), chat_id.trim());
        if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            target.push(':');
            target.push_str(thread_id);
        }
        self.send_agent_message(&target, body, false).await
    }

    /// Kanban notifier artifact upload hook. Default fails closed (unsupported);
    /// platform bridges that can upload media override it.
    async fn upload_artifact(
        &self,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        path: &Path,
        _metadata: Option<&Value>,
    ) -> Result<ArtifactDelivery, String> {
        let mut target = format!("{}:{}", platform.trim(), chat_id.trim());
        if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
            target.push(':');
            target.push_str(thread_id);
        }
        let _ = path;
        Err(format!(
            "platform bridge for {target} does not support artifact uploads"
        ))
    }
}

/// Turn-scoped messaging identity/context. `allowed_targets` is an explicit allowlist: an
/// empty list denies all `message_agent` targets (fail closed). The current chat coordinates
/// identify the inbound message the turn is answering, so reactions default to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessagingContext {
    pub agent_name: String,
    pub allowed_targets: Vec<String>,
    pub current_platform: Option<String>,
    pub current_chat_id: Option<String>,
    pub current_thread_id: Option<String>,
    pub current_message_id: Option<String>,
}

impl MessagingContext {
    pub fn from_env(profile: &Path) -> Self {
        Self::from_lookup(profile, &|name| std::env::var(name).ok())
    }

    /// Build the turn context from an explicit environment lookup (the gateway resolves the
    /// active profile's layered `.env` instead of mutating the process environment).
    pub fn from_lookup(profile: &Path, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let agent_name = lookup("HERMES_PROFILE")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                profile
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "worker".to_owned());
        let mut allowed_targets = Vec::new();
        for variable in [
            "HERMES_AGENT_MESSAGE_ALLOWLIST",
            "HERMES_MESSAGE_AGENT_ALLOWED_TARGETS",
        ] {
            if let Some(raw) = lookup(variable) {
                for item in raw.split(',') {
                    let item = item.trim();
                    if !item.is_empty() && !allowed_targets.iter().any(|existing| existing == item)
                    {
                        allowed_targets.push(item.to_owned());
                    }
                }
            }
        }
        Self {
            agent_name,
            allowed_targets,
            ..Self::default()
        }
    }

    pub fn target_allowed(&self, target: &str) -> bool {
        let target = target.trim();
        !target.is_empty()
            && self
                .allowed_targets
                .iter()
                .any(|allowed| allowed == "*" || allowed == target)
    }
}

pub fn message_agent_definition() -> Value {
    json!({
        "name": MESSAGE_AGENT_TOOL,
        "description": "Send a message to ANOTHER agent (teammate) routed through this gateway's authorized platform adapters. FIRE-AND-FORGET: validates every target against the explicit allowlist, prefixes your attribution server-side, delivers the composed message, and returns a dispatch ack (status + delivery_id + platform message id) rather than the teammate's reply. Targets may be a roster name or '<platform>:<chat_id>[:<thread_id>]'; up to 8 comma-separated targets fan out. Compose the message yourself and keep private content out of it.",
        "parameters": {
            "type": "object",
            "properties": {
                "target": {
                    "type": "string",
                    "description": format!("Who to message (a roster name or '<platform>:<chat_id>[:<thread>]'). Up to {FAN_OUT_MAX} comma-separated targets fan out.")
                },
                "message": {
                    "type": "string",
                    "description": format!("The message you composed for that agent (max {MESSAGE_MAX_CHARS} chars). Do not include the 'Message from …' prefix — it is added automatically.")
                },
                "constraints": {
                    "type": "string",
                    "description": "Limits their answer must respect (scope, length, format)."
                },
                "expecting": {
                    "type": "string",
                    "description": "What you need back from them; shown to them as the reply they owe you."
                },
                "expects_reply": {
                    "type": "boolean",
                    "description": "false: notify only — no reply is expected."
                },
                "cancel": {
                    "type": "string",
                    "description": "A delivery_id from your own ack to withdraw. Not supported by this port yet; fails closed."
                }
            },
            "required": ["target"],
            "additionalProperties": false
        }
    })
}

pub fn react_to_message_definition() -> Value {
    json!({
        "name": REACT_TO_MESSAGE_TOOL,
        "description": "React to a message with a single emoji through the gateway's platform adapter, or retract your reaction with an empty string. Defaults to the inbound message of the current turn; pass platform/chat_id/message_id explicitly to react to another allowlisted chat. One reaction per message: a different emoji replaces yours. Fail-closed outside a connected platform bridge or when the platform does not support reactions.",
        "parameters": {
            "type": "object",
            "properties": {
                "emoji": {
                    "type": "string",
                    "description": "The emoji to react with (e.g. '❤️', '😂', '👍'). Pass an empty string to remove your reaction."
                },
                "platform": {
                    "type": "string",
                    "description": "Optional platform name (telegram, discord, slack) when reacting outside the current chat."
                },
                "chat_id": {
                    "type": "string",
                    "description": "Optional chat id; required together with message_id when not reacting to the current turn's message."
                },
                "message_id": {
                    "type": "string",
                    "description": "Optional platform message id. Defaults to the triggering inbound message."
                },
                "messages_back": {
                    "type": "integer",
                    "description": "Optional history offset. Only 0 (the latest message) is supported by this port."
                }
            },
            "required": ["emoji"],
            "additionalProperties": false
        }
    })
}

fn reject_unknown(name: &str, args: &Value, allowed: &[&str]) -> Result<(), String> {
    let Some(object) = args.as_object() else {
        return Err(format!("{name}: arguments must be an object"));
    };
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "{name}: unknown parameter(s): {}. Valid parameters: {}. Nothing changed.",
            unknown.join(", "),
            allowed.join(", ")
        ));
    }
    Ok(())
}

fn error(message: impl AsRef<str>) -> String {
    json!({"error": message.as_ref()}).to_string()
}

fn wants_reply(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_i64().is_none_or(|value| value != 0),
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no"
        ),
        Some(other) => !matches!(other, Value::Bool(false)),
    }
}

fn envelope(message: &str, constraints: Option<&str>, expecting: Option<&str>) -> String {
    let mut parts = vec![message.trim().to_owned()];
    let mut typed = Vec::new();
    if let Some(constraints) = constraints.map(str::trim).filter(|value| !value.is_empty()) {
        typed.push(format!("Constraints: {constraints}"));
    }
    if let Some(expecting) = expecting.map(str::trim).filter(|value| !value.is_empty()) {
        typed.push(format!("Reply needed: {expecting}"));
    }
    if !typed.is_empty() {
        parts.push(typed.join("\n"));
    }
    parts.join("\n\n")
}

#[derive(Clone)]
pub struct MessageAgentTool {
    pub context: MessagingContext,
    pub messenger: Option<Arc<dyn PlatformMessenger>>,
}

impl MessageAgentTool {
    pub fn new(context: MessagingContext) -> Self {
        Self {
            context,
            messenger: None,
        }
    }

    pub async fn invoke(&self, args: &Value) -> String {
        if let Err(message) = reject_unknown(
            MESSAGE_AGENT_TOOL,
            args,
            &[
                "target",
                "message",
                "constraints",
                "expecting",
                "expects_reply",
                "cancel",
            ],
        ) {
            return error(message);
        }
        let cancel = args
            .get("cancel")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !cancel.is_empty() {
            return error(
                "message_agent: cancel is not supported by this port; no delivery was withdrawn. Do not retry.",
            );
        }
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if target.is_empty() {
            return error("message_agent: target is required.");
        }
        let message = args
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if message.is_empty() {
            return error(
                "message_agent: message is required — compose what you want to say to that agent.",
            );
        }
        let constraints = args.get("constraints").and_then(Value::as_str);
        let expecting = args.get("expecting").and_then(Value::as_str);
        let body = envelope(message, constraints, expecting);
        if body.chars().count() > MESSAGE_MAX_CHARS {
            return error(format!(
                "message_agent: message too long ({} chars > {MESSAGE_MAX_CHARS}). Send the essentials; share large content as a file path instead.",
                body.chars().count()
            ));
        }
        let mut targets = Vec::new();
        for target in target
            .split(',')
            .map(str::trim)
            .filter(|target| !target.is_empty())
        {
            if !targets.iter().any(|existing| existing == target) {
                targets.push(target.to_owned());
            }
        }
        if targets.len() > FAN_OUT_MAX {
            return error(format!(
                "message_agent: Too many targets ({} > {FAN_OUT_MAX}); message the ones the task needs.",
                targets.len()
            ));
        }
        if self.context.allowed_targets.is_empty() {
            return error(
                "message_agent: no agent targets are allowlisted for this session (set HERMES_AGENT_MESSAGE_ALLOWLIST or configure a roster). Refusing to send. Do not retry.",
            );
        }
        for target in &targets {
            if !self.context.target_allowed(target) {
                return error(format!(
                    "message_agent: target {target:?} is not in the agent message allowlist. Refusing to send."
                ));
            }
        }
        let Some(messenger) = self.messenger.as_ref() else {
            return error(
                "message_agent: no platform messaging bridge is connected to this session; refusing to send. Do not retry.",
            );
        };
        let expects_reply = wants_reply(args.get("expects_reply"));
        let signature = if self.context.agent_name.trim().is_empty() {
            "Message from agent: ".to_owned()
        } else {
            format!("Message from {}: ", self.context.agent_name.trim())
        };
        let prefix = if expects_reply {
            signature
        } else {
            format!("{signature}[no reply needed] ")
        };
        let wire = format!("{prefix}{body}");
        let mut deliveries = Vec::new();
        let mut failures = Vec::new();
        for target in &targets {
            match messenger
                .send_agent_message(target, &wire, expects_reply)
                .await
            {
                Ok(delivery) => {
                    let delivery_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
                    deliveries.push(json!({
                        "delivery_id": delivery_id,
                        "status": "sent",
                        "target": target,
                        "platform": delivery.platform,
                        "chat_id": delivery.chat_id,
                        "message_id": delivery.message_id,
                    }));
                }
                Err(reason) => failures.push(json!({"target": target, "error": reason})),
            }
        }
        if deliveries.is_empty() {
            return json!({"ok": false, "error": "message_agent: delivery failed", "failed": failures})
                .to_string();
        }
        json!({
            "ok": failures.is_empty(),
            "status": if failures.is_empty() { "sent" } else { "partial" },
            "deliveries": deliveries,
            "failed": failures,
            "expects_reply": expects_reply,
        })
        .to_string()
    }
}

#[derive(Clone)]
pub struct ReactToMessageTool {
    pub context: MessagingContext,
    pub messenger: Option<Arc<dyn PlatformMessenger>>,
}

impl ReactToMessageTool {
    pub fn new(context: MessagingContext) -> Self {
        Self {
            context,
            messenger: None,
        }
    }

    pub async fn invoke(&self, args: &Value) -> String {
        if let Err(message) = reject_unknown(
            REACT_TO_MESSAGE_TOOL,
            args,
            &[
                "emoji",
                "platform",
                "chat_id",
                "message_id",
                "messages_back",
            ],
        ) {
            return error(message);
        }
        let Some(emoji) = args.get("emoji").and_then(Value::as_str) else {
            return error("react_to_message: emoji is required (pass an empty string to retract).");
        };
        let emoji = emoji.trim();
        if emoji.chars().count() > EMOJI_MAX_CHARS || emoji.chars().any(char::is_control) {
            return error("react_to_message: emoji is invalid or too long.");
        }
        if let Some(back) = args.get("messages_back") {
            let back = back.as_i64().unwrap_or(-1);
            if back != 0 {
                return error(
                    "react_to_message: messages_back > 0 is not supported without a live desktop message store; react to the triggering message or pass message_id explicitly.",
                );
            }
        }
        let explicit_platform = args
            .get("platform")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let explicit_chat = args
            .get("chat_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let explicit_message = args
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let platform = explicit_platform
            .or(self.context.current_platform.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let chat_id = explicit_chat
            .or(self.context.current_chat_id.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let message_id = explicit_message
            .or(self.context.current_message_id.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let (Some(platform), Some(chat_id), Some(message_id)) = (platform, chat_id, message_id)
        else {
            return error(
                "react_to_message: no active platform message to react to. Pass platform, chat_id and message_id explicitly.",
            );
        };
        let is_current = self
            .context
            .current_platform
            .as_deref()
            .is_some_and(|current| current.eq_ignore_ascii_case(platform))
            && self
                .context
                .current_chat_id
                .as_deref()
                .is_some_and(|current| current == chat_id)
            && explicit_message
                .or(self.context.current_message_id.as_deref())
                .is_some_and(|current| current == message_id);
        if !is_current {
            let qualified = format!("{platform}:{chat_id}");
            if !self.context.target_allowed(&qualified) && !self.context.target_allowed(chat_id) {
                return error(format!(
                    "react_to_message: target {qualified:?} is not allowlisted for this session. Refusing to react."
                ));
            }
        }
        let Some(messenger) = self.messenger.as_ref() else {
            return error(
                "react_to_message: no platform messaging bridge is connected to this session; refusing to react. Do not retry.",
            );
        };
        match messenger.react(platform, chat_id, message_id, emoji).await {
            Ok(receipt) => json!({
                "success": true,
                "platform": receipt.platform,
                "chat_id": receipt.chat_id,
                "message_id": receipt.message_id,
                "emoji": receipt.emoji,
                "removed": receipt.removed,
            })
            .to_string(),
            Err(reason) => error(format!("react_to_message: {reason}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_appends_typed_constraints_and_reply_need() {
        assert_eq!(
            envelope(" hello ", Some(" be brief "), Some(" yes/no ")),
            "hello\n\nConstraints: be brief\nReply needed: yes/no"
        );
    }

    #[test]
    fn allowlist_defaults_closed_and_accepts_wildcard() {
        let mut context = MessagingContext::default();
        assert!(!context.target_allowed("telegram:1"));
        context.allowed_targets = vec!["telegram:1".to_owned()];
        assert!(context.target_allowed("telegram:1"));
        assert!(!context.target_allowed("telegram:2"));
        context.allowed_targets = vec!["*".to_owned()];
        assert!(context.target_allowed("discord:9"));
    }

    #[test]
    fn profile_lookup_builds_allowlist_and_agent_name() {
        let lookup = |name: &str| match name {
            "HERMES_PROFILE" => Some("  coder  ".to_owned()),
            "HERMES_AGENT_MESSAGE_ALLOWLIST" => Some("telegram:1, discord:2".to_owned()),
            "HERMES_MESSAGE_AGENT_ALLOWED_TARGETS" => Some("discord:2, slack:3".to_owned()),
            _ => None,
        };
        let context = MessagingContext::from_lookup(Path::new("/profiles/ignored"), &lookup);
        assert_eq!(context.agent_name, "coder");
        assert_eq!(
            context.allowed_targets,
            vec![
                "telegram:1".to_owned(),
                "discord:2".to_owned(),
                "slack:3".to_owned()
            ]
        );
        assert!(context.target_allowed("telegram:1"));
        assert!(!context.target_allowed("slack:9"));
    }
}
