//! Agent-to-agent messaging and platform/desktop reaction tools.
//!
//! Upstream registers `message_agent` only inside a Bot-Mode "Bot Chat" session and
//! `react_to_message` in `desktop_ui`. This port keeps both as explicit tools in the
//! `messaging` toolset, backed by a [`PlatformMessenger`] adapter installed by the gateway.
//! Bot-mode profiles additionally use the roster/peer/relay/local DM runtime in the
//! [`dm`] submodule. Both tools fail closed: without a live bridge, without an allowlisted
//! target, or when a platform adapter rejects/does not support the operation, they return a
//! structured error and never fall back to a shell-out or a different chat.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Map, Value, json};

pub mod author;
pub mod chain;
pub mod dm;
pub mod failure;
pub mod peer;
pub mod reactions;
pub mod relay;
pub mod roster;

pub use chain::{BotChain, BotChainSettings, ChainAdmission};
pub use dm::{
    BotModeRuntime, CompletionNotice, CompletionRegistry, DeliveryOutcome, DeliveryPoll,
    DeliveryStatusRow, DispatchAck, DispatchError, LocalDeliveryTransport, LocalDmOutcome,
    LocalDmRequest, SenderContext, message_envelope, split_targets,
};
pub use peer::{
    HttpPeerTransport, PeerDeliveryOutcome, PeerDeliveryRequest, PeerError, PeerTarget,
    PeerTransport,
};
pub use reactions::{
    MemoryReactionStore, MessageReactionStore, SqliteReactionStore, StoredReaction,
};
pub use relay::{
    RelayEnvelope, RelayReply, RelayStore, RemoteAgent, RemoteTargetMatch, read_remote_roster,
    write_remote_roster,
};
pub use roster::{
    BOT_CHAT_TITLE, BotProfile, BotRoster, FsRosterSource, NO_REPLY_MARKER, PeerConfig,
    RosterSource, discover_roster, protocol_section_cached,
};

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
/// Synthetic wake delivered to a Kanban subscription's creator session
/// (upstream `deliver_wake`: push adapters resume the creator session with a
/// full source, non-push adapters self-post with the raw session key).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KanbanWakeRequest {
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub session_key: String,
    pub text: String,
    pub diagnostic: bool,
    pub task_id: String,
    pub board: String,
    pub profile: Option<String>,
    pub chat_type: Option<String>,
    pub user_id: Option<String>,
    pub user_id_alt: Option<String>,
    pub scope_id: Option<String>,
    pub parent_chat_id: Option<String>,
}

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

    /// Batch artifact upload (images grouped into one batch by bridges that
    /// support it). Default preserves per-file `upload_artifact` semantics.
    async fn upload_artifacts(
        &self,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        paths: &[std::path::PathBuf],
        metadata: Option<&Value>,
    ) -> Vec<Result<ArtifactDelivery, String>> {
        let mut results = Vec::with_capacity(paths.len());
        for path in paths {
            results.push(
                self.upload_artifact(platform, chat_id, thread_id, path, metadata)
                    .await,
            );
        }
        results
    }

    /// Whether `platform` can push an internal wake into its session handler.
    /// Non-push adapters (e.g. api_server) rely on raw-session self-posts.
    fn supports_push(&self, _platform: &str) -> bool {
        true
    }

    /// Wake the creator session behind a subscription. Default fails closed so
    /// wake-only subscriptions are never silently acknowledged.
    async fn wake_session(&self, request: KanbanWakeRequest) -> Result<(), String> {
        let _ = request;
        Err("platform bridge does not support Kanban wake delivery".to_owned())
    }
}

/// Turn-scoped messaging identity/context. `allowed_targets` is an explicit allowlist: an
/// empty list denies all legacy `message_agent` targets (fail closed). The current chat
/// coordinates identify the inbound message the turn is answering, so reactions default to it.
#[derive(Debug, Clone, Default)]
pub struct MessagingContext {
    pub agent_name: String,
    pub allowed_targets: Vec<String>,
    pub current_platform: Option<String>,
    pub current_chat_id: Option<String>,
    pub current_thread_id: Option<String>,
    pub current_message_id: Option<String>,
    /// Active profile home (enables Bot Mode roster discovery and persisted reactions).
    pub profile_home: Option<PathBuf>,
    /// Durable session id / session key used by persisted message reactions and Bot Mode.
    pub session_id: Option<String>,
    pub session_key: Option<String>,
    /// Current session title; the Bot Mode gate requires exactly `Bot Chat`.
    pub session_title: Option<String>,
    /// Inbound turn author (bot-to-bot attribution/chain rules).
    pub turn_author: Option<author::TurnAuthor>,
    /// Inbound user message text for this turn (detects `[no reply needed]` chain markers).
    pub inbound_text: Option<String>,
    /// Whether a reply can wake this session later (default true for gateway turns).
    pub completion_notifications: bool,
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
        let session_id = lookup("HERMES_SESSION_ID")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let session_key = lookup("HERMES_SESSION_KEY")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let turn_author = author::turn_author_from_env(lookup);
        let session_title = lookup("HERMES_SESSION_TITLE")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Self {
            agent_name,
            allowed_targets,
            current_platform: None,
            current_chat_id: None,
            current_thread_id: None,
            current_message_id: None,
            profile_home: Some(profile.to_path_buf()),
            session_id,
            session_key,
            session_title,
            turn_author,
            inbound_text: lookup("HERMES_INBOUND_TEXT").filter(|text| !text.is_empty()),
            completion_notifications: lookup("HERMES_COMPLETION_NOTIFICATIONS")
                .map(|value| {
                    !matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "no"
                    )
                })
                .unwrap_or(true),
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

    /// Durable session identity used by persisted reactions.
    pub fn durable_session_id(&self) -> Option<&str> {
        self.session_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                self.session_key
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
            })
    }
}

pub fn message_agent_definition() -> Value {
    json!({
        "name": MESSAGE_AGENT_TOOL,
        "description": "Send a message to ANOTHER agent (teammate) on this install, a registered peer gateway, or another connected machine. FIRE-AND-FORGET: it validates the target against the explicit allowlist or live Bot Mode roster, prefixes your attribution server-side, delivers the composed message, and returns a dispatch ack (status + delivery_id) rather than the teammate's reply. Targets may be a roster name, '<peer>/<agent>' (or '<peer>'), '<handle>@<connection>', or '<platform>:<chat_id>[:<thread_id>]'; up to 8 comma-separated targets fan out. expects_reply=false sends an FYI that nothing answers. Compose the message yourself and keep private content out of it.",
        "parameters": {
            "type": "object",
            "properties": {
                "target": {
                    "type": "string",
                    "description": format!("Who to message ('hermes' is the default agent; a roster name, '<peer>/<agent>', '<handle>@<connection>', or '<platform>:<chat_id>[:<thread>]'). Up to {FAN_OUT_MAX} comma-separated names fan out: one combined reply.")
                },
                "message": {
                    "type": "string",
                    "description": format!("The message YOU composed for that agent (max {MESSAGE_MAX_CHARS} chars). Do not include the 'Message from …' prefix — it is added automatically.")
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
                    "description": "false: notify only — no reply comes back and nothing wakes you."
                },
                "cancel": {
                    "type": "string",
                    "description": "A delivery_id from your own ack: withdraw that queued request or stop the turn it started."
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
        "description": "React to a message with a single emoji, the way you'd tapback in iMessage. Use it like a person would: occasionally, when felt — not on every message, and never as a status signal. NEVER narrate or explain a reaction — the emoji appearing on the bubble is the whole point. Defaults to the user's most recent message (or the triggering inbound platform message when a live bridge is attached). One reaction per message: a different emoji replaces yours, an empty string retracts it.",
        "parameters": {
            "type": "object",
            "properties": {
                "emoji": {
                    "type": "string",
                    "description": "The emoji to react with (e.g. '❤️', '😂', '👍'). Pass an empty string to remove your reaction."
                },
                "message_row_id": {
                    "type": "integer",
                    "description": "Optional. The specific durable message to react to. Omit to react to the user's latest message, which is almost always what you want."
                },
                "messages_back": {
                    "type": "integer",
                    "description": "Optional. React to an EARLIER user message: 1 = the one before the latest, 2 = two before, and so on. For when something lands late — the joke you only got after answering."
                },
                "platform": {
                    "type": "string",
                    "description": "Optional platform name (telegram, discord, slack) when reacting through a live platform bridge outside the current chat."
                },
                "chat_id": {
                    "type": "string",
                    "description": "Optional platform chat id; required together with message_id when not reacting to the current turn's message."
                },
                "message_id": {
                    "type": "string",
                    "description": "Optional platform message id. Defaults to the triggering inbound message when a bridge is attached."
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
    dm::message_envelope(message, constraints, expecting)
}

#[derive(Clone)]
pub struct MessageAgentTool {
    pub context: MessagingContext,
    pub messenger: Option<Arc<dyn PlatformMessenger>>,
    /// Bot Mode roster/peer/relay/local DM runtime (roster source, peer transport, fake clock).
    pub bot_mode: Option<Arc<BotModeRuntime>>,
    /// Session key whose chain turn was already entered by this tool instance.
    chain_turn: Arc<std::sync::Mutex<Option<String>>>,
}

impl MessageAgentTool {
    pub fn new(context: MessagingContext) -> Self {
        Self {
            context,
            messenger: None,
            bot_mode: None,
            chain_turn: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn with_bot_mode(mut self, runtime: Arc<BotModeRuntime>) -> Self {
        self.bot_mode = Some(runtime);
        self
    }

    async fn invoke_bot_mode(
        &self,
        runtime: Arc<BotModeRuntime>,
        roster: BotRoster,
        profile_home: &Path,
        args: &Value,
    ) -> String {
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let mut sender = SenderContext::from_roster(&roster, profile_home)
            .with_turn_author(self.context.turn_author.clone());
        let cancel = args
            .get("cancel")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !cancel.is_empty() {
            return match runtime
                .cancel_own_delivery(&roster, &sender, target, cancel)
                .await
            {
                Ok(value) => value.to_string(),
                Err(err) => err.to_json_string(),
            };
        }
        if target.is_empty() {
            return DispatchError::roster(&roster, "target is required.").to_json_string();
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
        let targets = split_targets(target, &roster);
        if targets.is_empty() {
            return DispatchError::roster(&roster, "target is required.").to_json_string();
        }
        if targets.len() > FAN_OUT_MAX {
            return error(format!(
                "message_agent: Too many targets ({} > {FAN_OUT_MAX}); message the ones the task needs.",
                targets.len()
            ));
        }
        // Bot-to-bot chain gate (#137027): hop cap, duplicate asks and the reply rule run before
        // any transport. A definite no-send releases its ask/hop so a retry is not a duplicate.
        let session_key = self
            .context
            .durable_session_id()
            .unwrap_or("default")
            .to_owned();
        {
            let mut entered = self
                .chain_turn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entered.is_none() {
                runtime.begin_bot_turn(
                    profile_home,
                    &session_key,
                    self.context.turn_author.as_ref(),
                    self.context.inbound_text.as_deref(),
                );
                *entered = Some(session_key.clone());
            }
        }
        let keys: Vec<String> = targets
            .iter()
            .map(|target| chain::recipient_key(target, &roster, &sender))
            .collect();
        let mut admission = runtime.admit_bot_send(
            profile_home,
            &session_key,
            self.context.turn_author.as_ref(),
            &keys,
            &body,
        );
        if let Some(refusal) = admission.refusal.clone() {
            return error(refusal);
        }
        sender = sender.with_chain_hops(admission.envelope_hops());
        if targets.len() == 1
            && let Some(reason) = admission.refused.get(&keys[0])
        {
            return error(reason.clone());
        }
        let expects_reply = wants_reply(args.get("expects_reply"));
        let signature = sender.signature();
        let fan_out_group = (targets.len() > 1 && expects_reply)
            .then(|| format!("fanout-{}", uuid::Uuid::new_v4().simple()));
        let mut acks: Vec<Value> = Vec::new();
        let mut successful = 0usize;
        let mut member_ids: Vec<String> = Vec::new();
        for (target, key) in targets.iter().zip(keys.iter()) {
            if let Some(reason) = admission.refused.get(key) {
                let mut entry = Map::new();
                entry.insert("to".to_owned(), json!(format!("@{target}")));
                entry.insert("error".to_owned(), json!(reason));
                acks.push(Value::Object(entry));
                continue;
            }
            let target_expects_reply = expects_reply && !admission.notify_only.contains(key);
            let content = dm::attributed_content(&signature, &body, target_expects_reply);
            let result = runtime
                .dispatch_target(
                    &roster,
                    &sender,
                    target,
                    &content,
                    target_expects_reply,
                    fan_out_group.as_deref(),
                )
                .await;
            if targets.len() == 1 {
                return match result {
                    Ok(ack) => serde_json::to_value(ack)
                        .unwrap_or_else(|_| json!({"error": "message_agent: invalid ack"}))
                        .to_string(),
                    Err(err) => {
                        runtime.release_bot_send(profile_home, &mut admission, key);
                        err.to_json_string()
                    }
                };
            }
            match result {
                Ok(ack) => {
                    if ack.delivery_id.is_some() {
                        successful += 1;
                        if let Some(id) = ack.delivery_id.as_ref() {
                            member_ids.push(id.clone());
                        }
                    }
                    acks.push(serde_json::to_value(ack).unwrap_or(Value::Null));
                }
                Err(err) => {
                    runtime.release_bot_send(profile_home, &mut admission, key);
                    let mut entry = Map::new();
                    entry.insert("to".to_owned(), json!(format!("@{target}")));
                    if let Some(object) = err.to_value().as_object() {
                        for (key, value) in object {
                            entry.insert(key.clone(), value.clone());
                        }
                    }
                    acks.push(Value::Object(entry));
                }
            }
        }
        if let Some(group) = fan_out_group.as_ref() {
            runtime
                .notifications
                .finalize_group(group, member_ids.clone());
        }
        let reply_delivery = expects_reply.then_some("poll");
        if member_ids.is_empty() {
            return json!({
                "status": if successful > 0 { "queued" } else { "failed" },
                "fan_out": acks,
                "detail": if successful > 0 {
                    "Nothing to wait for. Do not resend to a teammate whose entry has no error."
                } else {
                    "Nothing was sent. Do not resend to a teammate whose entry has no error."
                },
            })
            .to_string();
        }
        let detail = if expects_reply {
            format!(
                "One combined completion carries every reply (or why not) once all {} settle or hit their bound — do NOT wait, poll or resend; finish your turn.",
                member_ids.len()
            )
        } else {
            "Nothing to wait for. Do not resend to a teammate whose entry has no error.".to_owned()
        };
        let mut payload = Map::new();
        payload.insert("status".to_owned(), json!("queued"));
        payload.insert("fan_out".to_owned(), Value::Array(acks));
        if let Some(reply_delivery) = reply_delivery {
            payload.insert("reply_delivery".to_owned(), json!(reply_delivery));
        }
        payload.insert("detail".to_owned(), json!(detail));
        Value::Object(payload).to_string()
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
        // Bot Mode gate: on a managed install the tool exists only in the canonical Bot Chat
        // session, and delivery uses roster/peer/relay transports rather than the legacy
        // platform allowlist. Legacy allowlist contexts (no profile home) keep working.
        let mut bot_mode_ctx: Option<(Arc<BotModeRuntime>, BotRoster, PathBuf)> = None;
        if let Some(profile_home) = self.context.profile_home.clone() {
            let roster_result = match self.bot_mode.as_ref() {
                Some(runtime) => runtime.discover(&profile_home),
                None => Ok(discover_roster(&profile_home)),
            };
            match roster_result {
                Err(gate_error) => {
                    return error(format!("Bot Mode gate check failed: {gate_error}"));
                }
                Ok(roster) => {
                    if roster.managed_any() {
                        if let Some(message) =
                            dm::bot_chat_gate_error(&roster, self.context.session_title.as_deref())
                        {
                            return error(message);
                        }
                        let runtime = self
                            .bot_mode
                            .clone()
                            .unwrap_or_else(|| Arc::new(BotModeRuntime::system()));
                        bot_mode_ctx = Some((runtime, roster, profile_home));
                    } else if self.context.session_title.as_deref().map(str::trim)
                        == Some(BOT_CHAT_TITLE)
                        && self.context.allowed_targets.is_empty()
                    {
                        return error(
                            "This install is not Bot-Mode-managed (no bot roster); message_agent is unavailable. Do not retry.",
                        );
                    }
                }
            }
        }
        if let Some((runtime, roster, profile_home)) = bot_mode_ctx {
            return self
                .invoke_bot_mode(runtime, roster, &profile_home, args)
                .await;
        }
        let cancel = args
            .get("cancel")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !cancel.is_empty() {
            return error(
                "message_agent: cancel is not supported without a Bot Mode roster; no delivery was withdrawn. Do not retry.",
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
                "message_agent: no agent targets are allowlisted for this session (set HERMES_AGENT_MESSAGE_ALLOWLIST or configure a Bot Mode roster). Refusing to send. Do not retry.",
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
            "Message from agent:".to_owned()
        } else {
            format!("Message from {}:", self.context.agent_name.trim())
        };
        let wire = dm::attributed_content(&signature, &body, expects_reply);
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

    /// Poll one delivery started by this process (or read its completion notice).
    pub async fn poll_delivery(
        &self,
        runtime: &BotModeRuntime,
        delivery_id: &str,
    ) -> Option<DeliveryPoll> {
        runtime.poll_delivery(delivery_id).await
    }

    /// Read the status strip for the current sender from the Bot Mode roster.
    pub fn delivery_status(
        &self,
        runtime: &BotModeRuntime,
        profile_home: &Path,
    ) -> Vec<DeliveryStatusRow> {
        let Ok(roster) = runtime.discover(profile_home) else {
            return Vec::new();
        };
        runtime
            .list_sender_deliveries(&roster, &roster.profile_name)
            .unwrap_or_default()
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

#[derive(Clone)]
pub struct ReactToMessageTool {
    pub context: MessagingContext,
    pub messenger: Option<Arc<dyn PlatformMessenger>>,
    /// Durable message store override; defaults to the profile SQLite store when `profile_home`
    /// is set.
    pub reaction_store: Option<Arc<dyn MessageReactionStore>>,
    /// Optional desktop event bridge for live painting (`message.reaction`).
    pub desktop_backend: Option<Arc<dyn crate::desktop_ui::DesktopBackend>>,
}

impl ReactToMessageTool {
    pub fn new(context: MessagingContext) -> Self {
        Self {
            context,
            messenger: None,
            reaction_store: None,
            desktop_backend: None,
        }
    }

    pub fn with_reaction_store(mut self, store: Arc<dyn MessageReactionStore>) -> Self {
        self.reaction_store = Some(store);
        self
    }

    pub fn with_desktop_backend(
        mut self,
        backend: Arc<dyn crate::desktop_ui::DesktopBackend>,
    ) -> Self {
        self.desktop_backend = Some(backend);
        self
    }

    fn reaction_store(&self) -> Option<Arc<dyn MessageReactionStore>> {
        if let Some(store) = &self.reaction_store {
            return Some(Arc::clone(store));
        }
        self.context.profile_home.as_ref().map(|root| {
            Arc::new(SqliteReactionStore::new(root.clone())) as Arc<dyn MessageReactionStore>
        })
    }

    fn invoke_message_store(
        &self,
        emoji: &str,
        message_row_id: Option<i64>,
        messages_back: Option<i64>,
    ) -> String {
        let Some(session_id) = self.context.durable_session_id().map(str::to_owned) else {
            return error(
                "react_to_message: No active session — reactions need a persisted conversation.",
            );
        };
        let Some(store) = self.reaction_store() else {
            return error("react_to_message: Session storage is unavailable.");
        };
        if self
            .context
            .profile_home
            .as_ref()
            .is_some_and(|root| !hermes_sqlite::session_store_exists(root))
            && self.reaction_store.is_none()
        {
            return error("react_to_message: Session storage is unavailable.");
        }
        let (row_id, target_role) = match message_row_id {
            Some(row_id) => {
                let role = match store.message_role(&session_id, row_id) {
                    Ok(role) => role.unwrap_or_else(|| "user".to_owned()),
                    Err(err) => return error(format!("react_to_message: {err}")),
                };
                (row_id, role)
            }
            None => {
                let back = messages_back.unwrap_or(0).max(0) as usize;
                let row_id = match store.latest_row_id(&session_id, "user", back) {
                    Ok(Some(row_id)) => row_id,
                    Ok(None) => {
                        return error(if back > 0 {
                            format!("react_to_message: No user message found {back} back.")
                        } else {
                            "react_to_message: No user message to react to yet.".to_owned()
                        });
                    }
                    Err(err) => return error(format!("react_to_message: {err}")),
                };
                (row_id, "user".to_owned())
            }
        };
        let emoji_value = (!emoji.is_empty()).then_some(emoji);
        let reactions =
            match store.set_reaction(&session_id, row_id, emoji_value, "agent", now_secs()) {
                Ok(Some(reactions)) => reactions,
                Ok(None) => {
                    return error(format!(
                        "react_to_message: Message {row_id} is not part of this conversation."
                    ));
                }
                Err(err) => {
                    return error(format!(
                        "react_to_message: Failed to set the reaction: {err}"
                    ));
                }
            };
        let reactions_value = serde_json::to_value(&reactions).unwrap_or_else(|_| json!([]));
        if let Some(backend) = &self.desktop_backend {
            let _ = backend.emit(
                "message.reaction",
                json!({"row_id": row_id, "reactions": reactions_value, "role": target_role}),
            );
        }
        json!({
            "success": true,
            "row_id": row_id,
            "reactions": reactions_value,
        })
        .to_string()
    }

    pub async fn invoke(&self, args: &Value) -> String {
        if let Err(message) = reject_unknown(
            REACT_TO_MESSAGE_TOOL,
            args,
            &[
                "emoji",
                "message_row_id",
                "messages_back",
                "platform",
                "chat_id",
                "message_id",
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
        let message_row_id = match args.get("message_row_id") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => match number.as_i64() {
                Some(value) if value >= 0 => Some(value),
                _ => {
                    return error(
                        "react_to_message: message_row_id must be a non-negative integer.",
                    );
                }
            },
            Some(_) => return error("react_to_message: message_row_id must be an integer."),
        };
        let messages_back = match args.get("messages_back") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => match number.as_i64() {
                Some(value) if value >= 0 => Some(value),
                _ => {
                    return error(
                        "react_to_message: messages_back must be a non-negative integer.",
                    );
                }
            },
            Some(_) => return error("react_to_message: messages_back must be an integer."),
        };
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
        let has_explicit_platform =
            explicit_platform.is_some() || explicit_chat.is_some() || explicit_message.is_some();
        let has_current_platform = self.context.current_platform.is_some()
            && self.context.current_chat_id.is_some()
            && self.context.current_message_id.is_some();
        let store_available = self.context.durable_session_id().is_some()
            && (self.reaction_store.is_some() || self.context.profile_home.is_some());
        let wants_store = message_row_id.is_some()
            || messages_back.unwrap_or(0) > 0
            || (!has_explicit_platform
                && !has_current_platform
                && (store_available || self.reaction_store.is_some()));
        if wants_store && !store_available {
            if let Some(back) = messages_back.filter(|back| *back > 0)
                && has_current_platform
                && message_row_id.is_none()
            {
                return error(format!(
                    "react_to_message: messages_back={back} is not supported without a live desktop message store; react to the triggering message or pass message_id explicitly."
                ));
            }
            if self.context.durable_session_id().is_none() {
                return error(
                    "react_to_message: No active session — reactions need a persisted conversation.",
                );
            }
            return error("react_to_message: Session storage is unavailable.");
        }
        if wants_store {
            return self.invoke_message_store(emoji, message_row_id, messages_back);
        }
        if let Some(back) = messages_back.filter(|back| *back > 0) {
            return error(format!(
                "react_to_message: messages_back={back} is not supported without a live desktop message store; react to the triggering message or pass message_id explicitly."
            ));
        }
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
            "HERMES_SESSION_ID" => Some("sess-1".to_owned()),
            "HERMES_COMPLETION_NOTIFICATIONS" => Some("false".to_owned()),
            _ => None,
        };
        let context = MessagingContext::from_lookup(Path::new("/tmp/plain-profile"), &lookup);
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
        assert_eq!(context.session_id.as_deref(), Some("sess-1"));
        assert!(!context.completion_notifications);
        assert_eq!(
            context.profile_home.as_deref(),
            Some(Path::new("/tmp/plain-profile"))
        );
    }
}
