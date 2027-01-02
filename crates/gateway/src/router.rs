//! Inbound message router: the messaging half of upstream `GatewayRunner`
//! (`gateway/run_inbound.py`, `run_busy.py`, `slash_commands_session.py`).
//!
//! Each platform's listener hands [`MessageEvent`]s to [`GatewayRouter::handle`], which
//! 1. authorizes the sender (allowlists, pairing) and answers unknown DMs with a pairing code,
//!    a one-time decline or silence;
//! 2. maps the source to a session key and the key to a stored session (`/new` and `/reset`
//!    start a fresh one);
//! 3. runs one agent turn per session at a time: a message that arrives while the session is
//!    busy interrupts the running turn (default), waits behind it (`busy_input_mode: queue`),
//!    or is injected into it (`busy_input_mode: steer`), with a debounced acknowledgement;
//! 4. sends the reply back through the platform, chunked to its message limit;
//! 5. persists pending events and route ownership so queued/interrupted turns resume after a
//!    restart, and refuses new turns while the shared drain marker is active.
//!
//! Not ported: streaming edits.
//! `/new`, `/reset`, `/status`, `/model`, `/approvals`, `/help`, `/whoami`, `/queue`, `/steer`,
//! `/stop`, `/approve`, `/deny` and `/rollback` are handled; inbound replies carry reply/media
//! context, bot-authored traffic passes the loop guard, idle/daily reset policy is applied on
//! access, and admitted events are mirrored into the durable SQLite admission FIFO.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermes_runtime::SteerQueue;

use anyhow::Result;
use async_trait::async_trait;
use hermes_contracts::SessionId;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::approval::{
    APPROVAL_CANCELLED_NOTICE, ApprovalRegistry, MessagingApprovalPrompt,
    approval_timeout_for_profile, authority_for_source as approval_authority_for_source,
};
use crate::authz::{AuthzNames, is_authorized_with_config, unauthorized_dm_behavior};
use crate::bot_loop_guard::{BotLoopGuard, BotTurnResult, configured_bot_user};
use crate::chunking::chunk_markdown_message_with;
use crate::clarify::{
    CANCELLED, ClarifyRegistry, MessagingClarifyPrompt, TextOutcome, authority_for_source,
    clarify_timeout_for_profile,
};
use crate::continuity::{LifecycleTracker, drain_requested};
use crate::dead_targets::DeadTargetRegistry;
use crate::inbound_context;
use crate::messaging::outbound;
use crate::pairing::{self, PairingStore};
use crate::platform::{ChatType, MessageEvent, MessageType, Platform, PlatformId, SessionSource};
use crate::prompt_hooks::{PromptHookObserver, RuntimePromptHookObserver};
use crate::routes::{ModelOverride, RouteIndex};
use crate::session_key::build_session_key;
use crate::settings::{BusyMode, DmBehavior, GatewaySettings};
use crate::unauthorized::{UnauthorizedOwnerNotifier, owner_hint};

/// Upstream `gateway.turn_error`.
pub const TURN_ERROR_REPLY: &str = "Sorry, I encountered an error.";
pub const RESET_EXISTING_REPLY: &str = "✨ Session reset! Starting fresh.";
pub const RESET_NEW_REPLY: &str = "✨ New session started!";
/// Busy acknowledgements are sent at most this often per session.
pub const BUSY_ACK_DEBOUNCE: Duration = Duration::from_secs(30);
/// Telegram's typing indicator lasts about five seconds.
const TYPING_REFRESH: Duration = Duration::from_secs(4);
/// New inbound turns are refused while the external drain marker is active.
pub const DRAIN_REJECT_REPLY: &str =
    "⏳ Gateway is draining and is not accepting new work right now.";
pub const QUEUE_USAGE_REPLY: &str = "Usage: /queue <message>";
pub const STEER_USAGE_REPLY: &str = "Usage: /steer <message>";
pub const QUEUE_COMMAND_ACK: &str = "⏳ Queued for the next turn.";
pub const STEER_COMMAND_ACK: &str = "⚡ Steering the current turn.";
pub const STEER_QUEUED_REPLY: &str = "⏳ Steer queued for the next turn.";
pub const STOP_REPLY: &str = "⚡ Stopped the current task.";
/// Upstream `QUEUE_FULL_REPLY` (`gateway/session_ingress.py`).
pub const QUEUE_FULL_REPLY: &str = "⏳ Too many messages are already waiting in this conversation; send this again after the current reply.";
/// Upstream `ALREADY_ADMITTED_REPLY` (`gateway/session_ingress.py`).
pub const ALREADY_ADMITTED_REPLY: &str = "⚠️ Hermes already received a different message under this message id, so this version was not saved. Send it again as a new message to continue.";
/// Usage line for `/model`.
pub const MODEL_USAGE_REPLY: &str = "Usage: /model [<name> [--provider <slug>] | reset]";
/// Supported gateway slash commands listed by `/help`.
pub const HELP_REPLY: &str = "Supported commands:\n/new [title], /reset — start a fresh session\n/status — show session, model, state and approvals\n/model [<name> [--provider <slug>]] | /model reset — show or switch this chat's model\n/approvals [manual|smart|off] — show or set the approval mode\n/queue <message>, /steer <message>, /stop — queue, steer or stop turns\n/approve [all] [session|always], /deny [all] [reason] — answer pending approvals\n/rollback [n] — list or restore filesystem checkpoints";

/// One agent turn the router asks for.
pub struct TurnRequest {
    pub platform: PlatformId,
    pub session_id: SessionId,
    pub text: String,
    /// Fired when a newer message interrupts this turn or the gateway shuts down.
    pub cancel: CancellationToken,
    /// Guidance queued for delivery into this running turn's tool boundaries.
    pub steer: SteerQueue,
    /// Messaging clarify prompt surface for this turn (the clarify tool is only exposed when
    /// this is present).
    pub clarify: Option<Arc<dyn hermes_tools::clarify::ClarifyPrompt>>,
    /// Messaging approval prompt surface for this turn (cards/buttons or typed `/approve`).
    pub approval: Option<Arc<dyn hermes_runtime::approval::ApprovalPrompt>>,
    /// Gateway conversation routing key (session-key route) for background process routing.
    pub session_key: Option<String>,
    /// Session-scoped `/model` override persisted on the route (non-secret keys only).
    pub model_override: Option<ModelOverride>,
    /// Per-channel/topic ephemeral prompt layered onto the profile system prompt for this turn
    /// only (never persisted into the session prompt).
    pub channel_prompt: Option<String>,
}

/// Runs agent turns; the production runner is [`crate::api_server::AgentTurnRunner`].
#[async_trait]
pub trait TurnRunner: Send + Sync {
    /// The turn's final reply text.
    async fn run(&self, request: TurnRequest) -> Result<String>;

    /// Run a turn that arrived from a messaging platform, with the inbound event source
    /// available for turn-scoped tool context (reactions, allowlisted agent messages).
    async fn run_with_source(
        &self,
        request: TurnRequest,
        _source: Option<SessionSource>,
    ) -> Result<String> {
        self.run(request).await
    }

    /// Drain completion notices routed to `session_key` at turn admission/drain boundaries.
    fn drain_turn_notifications(&self, _session_key: &str) -> Vec<String> {
        Vec::new()
    }

    /// Advance background process heartbeats/detached liveness for this host.
    fn tick_background(&self) {}

    /// Invoke one plugin/shell lifecycle hook for gateway events (`pre_gateway_dispatch`,
    /// `post_gateway_admission`, `pre_command`, session boundaries). The default runner has no
    /// hook host; results are ignored except where a caller consumes a documented directive.
    async fn invoke_hook(
        &self,
        _name: &str,
        _payload: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        Vec::new()
    }
}

pub type SharedEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Adapts a router [`TurnRunner`]'s hook entry point into the shared [`hermes_runtime::TurnHooks`]
/// chain used by the gateway prompt observers.
struct RunnerTurnHooks(Arc<dyn TurnRunner>);

#[async_trait]
impl hermes_runtime::TurnHooks for RunnerTurnHooks {
    async fn invoke_hook(&self, name: &str, payload: serde_json::Value) -> Vec<serde_json::Value> {
        self.0.invoke_hook(name, payload).await
    }
}

struct Route {
    platform: Arc<dyn Platform>,
    authz: AuthzNames,
}

struct Busy {
    cancel: CancellationToken,
    queue: VecDeque<MessageEvent>,
    started: Instant,
    last_ack: Option<Instant>,
    steer: SteerQueue,
    steered: Vec<MessageEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InboundCommand {
    Auto,
    Queue,
    Steer,
}

enum Admission {
    Started,
    Queued { ack: Option<String>, depth: usize },
    Steered { ack: Option<String> },
}

enum AdmissionRecord {
    Proceed(Option<i64>),
    Dropped,
    Reply(&'static str),
}

pub struct GatewayRouter {
    platforms: HashMap<PlatformId, Route>,
    settings: GatewaySettings,
    profile: Option<String>,
    profile_root: PathBuf,
    pairing: Option<PairingStore>,
    routes: RouteIndex,
    runner: Arc<dyn TurnRunner>,
    env: SharedEnv,
    sessions: Mutex<HashMap<String, Busy>>,
    clarify: Arc<ClarifyRegistry>,
    approvals: Arc<ApprovalRegistry>,
    slash_confirms: Arc<crate::slash_confirm::SlashConfirmRegistry>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    lifecycle: Arc<LifecycleTracker>,
    bot_loop: BotLoopGuard,
    owner_notices: Mutex<UnauthorizedOwnerNotifier>,
    dead_targets: Option<Arc<DeadTargetRegistry>>,
}

/// `/name args` → (`/name` lower-cased without an `@bot` suffix, args).
pub fn parse_command(text: &str) -> Option<(String, String)> {
    let text = text.trim_start();
    if !text.starts_with('/') {
        return None;
    }
    let (head, args) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(head, args)| (head, args.trim()));
    let name = head.split('@').next().unwrap_or(head).to_lowercase();
    (name.len() > 1).then(|| (name, args.to_owned()))
}

fn busy_ack(mode: BusyMode, elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    let detail = if minutes > 0 {
        format!(" ({minutes} min elapsed)")
    } else {
        String::new()
    };
    match mode {
        BusyMode::Interrupt => {
            format!("⚡ Interrupting current task{detail}. I'll respond to your message shortly.")
        }
        BusyMode::Queue => {
            format!(
                "⏳ Queued for the next turn{detail}. I'll respond once the current task finishes."
            )
        }
        BusyMode::Steer => {
            format!("⚡ Steering the current task{detail}. I'll incorporate your message shortly.")
        }
    }
}

fn bot_conversation(profile: Option<&str>, source: &SessionSource) -> String {
    // One budget per conversation, not per sender pair: a per-pair key would hand N bots N budgets.
    format!(
        "{}:{}:{}",
        profile.unwrap_or_default(),
        source.platform,
        source.chat_id
    )
}

fn source_hook_payload(source: &SessionSource) -> serde_json::Value {
    json!({
        "platform": source.platform.as_str(),
        "chat_id": source.chat_id,
        "chat_type": source.chat_type.as_str(),
        "chat_name": source.chat_name,
        "thread_id": source.thread_id,
        "user_id": source.user_id,
        "user_name": source.user_name,
        "message_id": source.message_id,
        "is_bot": source.is_bot,
        "profile": source.profile,
    })
}

fn event_hook_payload(event: &MessageEvent) -> serde_json::Value {
    let mut payload = source_hook_payload(&event.source);
    if let Some(object) = payload.as_object_mut() {
        object.insert("text".to_owned(), json!(event.text));
        object.insert("message_id".to_owned(), json!(event.message_id));
        object.insert("media_count".to_owned(), json!(event.media.len()));
        object.insert(
            "event".to_owned(),
            serde_json::to_value(event).unwrap_or_else(|_| json!({})),
        );
    }
    payload
}

fn is_escape_hatch_command(command: &str) -> bool {
    matches!(command, "/approve" | "/deny" | "/stop")
}

fn canonical_command(command: &str, reset_triggers: &[String]) -> Option<String> {
    if is_escape_hatch_command(command) {
        return None;
    }
    if matches!(command, "/new" | "/reset")
        || reset_triggers
            .iter()
            .any(|trigger| trigger.eq_ignore_ascii_case(command))
    {
        return Some("new".to_owned());
    }
    match command {
        "/status" | "/model" | "/approvals" | "/help" | "/whoami" | "/version" | "/rollback"
        | "/queue" | "/steer" => Some(command.trim_start_matches('/').to_owned()),
        _ => None,
    }
}

fn approval_mode_name(mode: hermes_config::approval::ApprovalMode) -> &'static str {
    use hermes_config::approval::ApprovalMode;
    match mode {
        ApprovalMode::Manual => "manual",
        ApprovalMode::Smart => "smart",
        ApprovalMode::Off => "off",
    }
}

impl GatewayRouter {
    pub fn new(
        settings: GatewaySettings,
        profile: Option<String>,
        pairing: Option<PairingStore>,
        routes: RouteIndex,
        runner: Arc<dyn TurnRunner>,
        env: SharedEnv,
    ) -> Self {
        let profile_root = routes.profile_root();
        let lifecycle = Arc::new(LifecycleTracker::new(&profile_root));
        let bot_loop = BotLoopGuard::new(settings.bot_loop_guard.clone());
        let prompt_observer: Arc<dyn PromptHookObserver> = Arc::new(
            RuntimePromptHookObserver::new(Arc::new(RunnerTurnHooks(Arc::clone(&runner)))),
        );
        let approvals = Arc::new(
            ApprovalRegistry::with_queue(Arc::new(hermes_sqlite::SqliteApprovalQueue::open(
                &profile_root,
            )))
            .with_prompt_observer(Arc::clone(&prompt_observer)),
        );
        Self {
            platforms: HashMap::new(),
            settings,
            profile,
            profile_root,
            pairing,
            routes,
            runner,
            env,
            sessions: Mutex::default(),
            clarify: Arc::new(ClarifyRegistry::new().with_prompt_observer(prompt_observer)),
            approvals,
            slash_confirms: Arc::new(crate::slash_confirm::SlashConfirmRegistry::new()),
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            lifecycle,
            bot_loop,
            owner_notices: Mutex::new(UnauthorizedOwnerNotifier::default()),
            dead_targets: None,
        }
    }

    /// Attach the persistent dead-target registry so direct replies short-circuit known-dead
    /// chats and self-heal/mark whole-chat failures (upstream `record_send_outcome`).
    #[must_use]
    pub fn with_dead_targets(mut self, registry: Arc<DeadTargetRegistry>) -> Self {
        self.dead_targets = Some(registry);
        self
    }

    /// Serve `platform`, authorizing its senders with `authz`.
    pub fn add_platform(&mut self, platform: Arc<dyn Platform>, authz: AuthzNames) {
        platform.attach_clarify_registry(Arc::clone(&self.clarify));
        platform.attach_approval_registry(Arc::clone(&self.approvals));
        platform.attach_slash_confirm_registry(Arc::clone(&self.slash_confirms));
        self.platforms
            .insert(platform.id(), Route { platform, authz });
    }

    /// Attach the gateway platform-boundary observer (`gateway_platform_event`) to every served
    /// adapter. Normalized envelopes are re-authorized through the router's profile auth chain
    /// before the hook chain runs.
    pub fn attach_platform_event_hooks(self: &Arc<Self>) {
        for route in self.platforms.values() {
            let router = Arc::clone(self);
            route
                .platform
                .attach_platform_event_handler(Arc::new(move |event, source| {
                    let router = Arc::clone(&router);
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            router.handle_platform_event(event, source).await;
                        });
                    }
                }));
        }
    }

    /// Authorize and dispatch one normalized platform-boundary event
    /// (`{platform, event_type, payload}`) to the profile's hook chain. Returns whether the
    /// source was authorized (the hook results are observer-only).
    pub async fn handle_platform_event(
        &self,
        event: serde_json::Value,
        source: SessionSource,
    ) -> bool {
        let Some(route) = self.platforms.get(&source.platform) else {
            return false;
        };
        if !is_authorized_with_config(
            &source,
            &route.authz,
            self.pairing.as_ref(),
            &|name| (self.env)(name),
            self.settings.platform(source.platform.as_str()),
        ) {
            return false;
        }
        self.runner
            .invoke_hook("gateway_platform_event", event)
            .await;
        true
    }

    /// Shared gateway clarify queue (for tests and host surfaces).
    pub fn clarify_registry(&self) -> Arc<ClarifyRegistry> {
        Arc::clone(&self.clarify)
    }

    /// Shared gateway approval queue (for tests and host surfaces).
    pub fn approval_registry(&self) -> Arc<ApprovalRegistry> {
        Arc::clone(&self.approvals)
    }

    /// Shared gateway slash-command confirmation registry (adapter callbacks resolve pending
    /// handlers through it).
    pub fn slash_confirm_registry(&self) -> Arc<crate::slash_confirm::SlashConfirmRegistry> {
        Arc::clone(&self.slash_confirms)
    }

    pub fn platform_ids(&self) -> Vec<PlatformId> {
        let mut ids: Vec<PlatformId> = self.platforms.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Busy>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn session_key(&self, source: &SessionSource) -> String {
        build_session_key(
            source,
            self.settings.group_sessions_per_user,
            self.settings.thread_sessions_per_user,
            self.profile.as_deref(),
        )
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    /// Runtime heartbeat/ownership snapshot for health surfaces and tests.
    pub fn runtime_snapshot(&self) -> serde_json::Value {
        self.lifecycle.snapshot()
    }

    /// Publish the served profile roster into the runtime status record.
    pub fn publish_served_profiles(&self, profiles: Vec<String>) {
        self.lifecycle.publish_served_profiles(profiles);
    }

    pub fn pending_count(&self) -> usize {
        self.routes.pending_len()
    }

    /// Whether a turn is running (or queued) for the key.
    pub fn is_busy(&self, key: &str) -> bool {
        self.lock_sessions().contains_key(key)
    }

    /// Wait until every running and queued turn has finished.
    pub async fn wait_idle(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }

    /// Resume pending events persisted before a restart. Every event is re-authorized by
    /// [`Self::handle`], so changed allowlists/pairing fail closed. The durable SQLite admission
    /// FIFO supplies global arrival order; older route-file pending events are the fallback.
    pub async fn resume_pending(self: &Arc<Self>) {
        if let Err(error) = hermes_sqlite::recover_running_gateway_admissions(&self.profile_root) {
            eprintln!("[gateway] could not recover running admissions: {error:#}");
        }
        let admissions = hermes_sqlite::pending_gateway_admissions(&self.profile_root, None)
            .unwrap_or_else(|error| {
                eprintln!("[gateway] could not read pending admissions: {error:#}");
                Vec::new()
            });
        let pending: Vec<(String, MessageEvent)> = if admissions.is_empty() {
            self.routes.pending_events()
        } else {
            admissions
                .into_iter()
                .filter_map(|row| {
                    let mut event: MessageEvent = match serde_json::from_str(&row.payload) {
                        Ok(event) => event,
                        Err(error) => {
                            eprintln!(
                                "[gateway] dropping unreadable admission {}: {error}",
                                row.seq
                            );
                            let _ = hermes_sqlite::settle_gateway_admission(
                                &self.profile_root,
                                row.seq,
                                hermes_sqlite::AdmissionStatus::Cancelled,
                                Some("invalid_payload"),
                            );
                            return None;
                        }
                    };
                    event.admission_seq = Some(row.seq);
                    Some((row.session_key, event))
                })
                .collect()
        };
        if pending.is_empty() {
            return;
        }
        self.lifecycle.note_resumed(pending.len());
        for (_key, event) in pending {
            if self.shutdown.is_cancelled() {
                break;
            }
            self.handle_event(event, true).await;
        }
    }

    /// Connect every platform, listen until `shutdown`, then stop running turns and disconnect.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) -> Result<()> {
        let (sender, mut receiver) = mpsc::channel::<MessageEvent>(256);
        let mut listeners = Vec::new();
        for route in self.platforms.values() {
            let platform = route.platform.clone();
            if !platform.connect().await? {
                anyhow::bail!("{} did not connect", platform.id());
            }
            println!("Gateway platform connected: {}", platform.id());
            {
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
            }
            let sender = sender.clone();
            let stop = shutdown.child_token();
            listeners.push(tokio::spawn(async move {
                let id = platform.id();
                if let Err(error) = platform.listen(sender, stop).await {
                    eprintln!("[gateway] {id} listener stopped: {error:#}");
                }
            }));
        }
        drop(sender);
        self.lifecycle.mark_running();
        self.resume_pending().await;
        let heartbeat = {
            let lifecycle = Arc::clone(&self.lifecycle);
            let stop = shutdown.clone();
            let idle_exit_seconds = self.settings.idle_exit_seconds;
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        _ = ticker.tick() => {
                            lifecycle.heartbeat();
                            if lifecycle.idle_expired_now(idle_exit_seconds) {
                                eprintln!(
                                    "[gateway] idle for {}s; stopping the unmanaged gateway",
                                    idle_exit_seconds
                                );
                                stop.cancel();
                                break;
                            }
                        }
                    }
                }
            })
        };
        let mut notification_ticker = tokio::time::interval(Duration::from_secs(2));
        notification_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                event = receiver.recv() => match event {
                    Some(event) => self.handle(event).await,
                    None => break,
                },
                _ = notification_ticker.tick() => {
                    self.runner.tick_background();
                    self.poll_notifications().await;
                },
            }
        }
        self.lifecycle.mark_draining("shutdown");
        self.shutdown.cancel();
        self.clarify.clear_all();
        let retired = self.approvals.clear_all("shutdown");
        for pending in retired {
            if let Some(platform) = pending.platform.as_ref()
                && let Some(route) = self.platforms.get(platform)
            {
                route
                    .platform
                    .retire_approval_card(&pending.request_id, APPROVAL_CANCELLED_NOTICE)
                    .await;
            }
        }
        let sessions: Vec<CancellationToken> = self
            .lock_sessions()
            .values()
            .map(|busy| busy.cancel.clone())
            .collect();
        for cancel in sessions {
            cancel.cancel();
        }
        self.tasks.close();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.tasks.wait()).await;
        heartbeat.abort();
        for listener in listeners {
            let _ = listener.await;
        }
        for route in self.platforms.values() {
            if let Err(error) = route.platform.disconnect().await {
                eprintln!(
                    "[gateway] {} disconnect failed: {error:#}",
                    route.platform.id()
                );
            }
        }
        self.lifecycle.mark_stopped();
        Ok(())
    }

    /// Drain process/subagent completion notices for idle routed sessions and admit each as a
    /// notification turn (upstream gateway process-watcher / watch-event injection). Busy
    /// sessions keep their notices queued until the next idle poll or post-turn drain.
    pub async fn poll_notifications(self: &Arc<Self>) -> usize {
        if self.shutdown.is_cancelled() || drain_requested(&self.profile_root) {
            return 0;
        }
        let mut delivered = 0;
        for key in self.routes.keys() {
            if self.shutdown.is_cancelled() || self.is_busy(&key) {
                continue;
            }
            let Some(entry) = self.routes.entry(&key) else {
                continue;
            };
            let Some(platform_name) = entry.platform.clone() else {
                continue;
            };
            let platform_id = PlatformId::new(&platform_name);
            if !self.platforms.contains_key(&platform_id) {
                continue;
            }
            let Some(chat_id) = entry.chat_id.clone().filter(|id| !id.is_empty()) else {
                continue;
            };
            let texts = self.runner.drain_turn_notifications(&key);
            if texts.is_empty() {
                continue;
            }
            let mut source = SessionSource::new(platform_id, chat_id);
            source.chat_type = match entry.chat_type.as_deref() {
                Some("group") => ChatType::Group,
                Some("forum") => ChatType::Forum,
                Some("channel") => ChatType::Channel,
                Some("thread") => ChatType::Thread,
                _ => ChatType::Dm,
            };
            source.thread_id = entry.thread_id.clone();
            source.user_id = entry.user_id.clone();
            source.profile = self.profile.clone();
            let mut event = MessageEvent::text(source, texts.join("\n\n"));
            event.message_type = MessageType::Text;
            self.handle(event).await;
            delivered += 1;
        }
        delivered
    }

    /// Admit one inbound message. Turns run on spawned tasks; this returns once the message
    /// is queued, answered (pairing, `/new`, busy ack, drain notice) or dropped.
    pub async fn handle(self: &Arc<Self>, event: MessageEvent) {
        self.handle_event(event, false).await;
    }

    async fn handle_event(self: &Arc<Self>, event: MessageEvent, resumed: bool) {
        let mut event = event;
        let Some(route) = self.platforms.get(&event.source.platform) else {
            eprintln!(
                "[gateway] dropping a message for unserved platform {}",
                event.source.platform
            );
            return;
        };
        let platform = route.platform.clone();
        let env = self.env.clone();
        let names = route.authz.clone();
        let key = self.session_key(&event.source);
        // Platforms without a native bot flag (Matrix, Signal, IRC, ...) can opt peer bots in
        // through `platforms.<name>.extra.bot_users`; mark them before authz and the loop guard.
        if !event.source.is_bot
            && configured_bot_user(
                self.settings.platform(event.source.platform.as_str()),
                event.source.user_id.as_deref(),
            )
        {
            event.source.is_bot = true;
        }
        // Upstream `pre_gateway_dispatch`: at ingress, before auth, so plugins can skip/rewrite
        // or handle unauthorized senders. Replayed admitted rows never re-fire it.
        if !resumed {
            let results = self
                .runner
                .invoke_hook("pre_gateway_dispatch", event_hook_payload(&event))
                .await;
            for result in results {
                let Some(object) = result.as_object() else {
                    continue;
                };
                match object.get("action").and_then(serde_json::Value::as_str) {
                    Some("skip") => {
                        eprintln!(
                            "[gateway] pre_gateway_dispatch skipped message on {}: {}",
                            event.source.platform,
                            object
                                .get("reason")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("plugin skip")
                        );
                        self.drop_event(&key, &event, "pre_gateway_dispatch");
                        return;
                    }
                    Some("rewrite") => {
                        if let Some(text) = object.get("text").and_then(serde_json::Value::as_str) {
                            event.text = text.to_owned();
                        }
                        break;
                    }
                    Some("allow") => break,
                    _ => {}
                }
            }
        }
        if !is_authorized_with_config(
            &event.source,
            &names,
            self.pairing.as_ref(),
            &|name| env(name),
            self.settings.platform(event.source.platform.as_str()),
        ) {
            self.drop_event(&key, &event, "unauthorized");
            self.unauthorized(&platform, &names, &event.source).await;
            return;
        }
        if event.text.trim().is_empty() && event.media.is_empty() {
            self.drop_event(&key, &event, "empty");
            return;
        }
        if drain_requested(&self.profile_root) {
            if resumed {
                return;
            }
            let thread = event.source.thread_id.clone();
            self.send(
                &platform,
                &event.source.chat_id,
                DRAIN_REJECT_REPLY,
                event.message_id.as_deref(),
                thread.as_deref(),
            )
            .await;
            return;
        }
        // Bot-to-bot loop guard: admits only authorized bot traffic, caps the per-conversation
        // sliding budget with a cooldown, and applies the chain rules (hops, duplicate asks,
        // answer-to-an-answer, billing/auth hold).
        let conversation = bot_conversation(self.profile.as_deref(), &event.source);
        if event.source.is_bot {
            let (allowed, state) = self.bot_loop.admit(&conversation);
            if !allowed {
                eprintln!(
                    "[gateway] Bot loop guard dropped a bot message in {} chat {} ({state})",
                    event.source.platform, event.source.chat_id
                );
                self.drop_event(&key, &event, "bot_loop_guard");
                return;
            }
        }
        {
            let (allowed, state) = self.bot_loop.chain_admit(
                &conversation,
                event.source.user_id.as_deref().unwrap_or_default(),
                &event.text,
                event.source.is_bot,
            );
            if !allowed {
                eprintln!(
                    "[gateway] Bot loop guard ended a bot exchange in {} chat {} ({state})",
                    event.source.platform, event.source.chat_id
                );
                self.drop_event(&key, &event, "bot_loop_guard");
                return;
            }
        }
        // Idle/daily reset policy is evaluated on user-activity turns only (not slash commands,
        // which must keep their command text intact).
        if !event.text.trim_start().starts_with('/')
            && !self.is_busy(&key)
            && let Some(note) = self.apply_reset_policy(&key, &platform, &event).await
        {
            event.text = if event.text.trim().is_empty() {
                note
            } else {
                format!("{note}\n\n{}", event.text)
            };
        }
        // A typed reply to a pending clarify intercepts before commands/busy admission so a
        // numeric choice or free-text answer unblocks the waiting tool instead of queueing as a
        // follow-up turn. Slash commands are never clarify answers.
        if !event.text.trim().starts_with('/')
            && self.intercept_clarify(&key, &platform, &event).await
        {
            return;
        }
        if let Some((command, args)) = parse_command(&event.text) {
            if !resumed
                && let Some(canonical) = canonical_command(&command, &self.settings.reset_triggers)
            {
                self.runner
                    .invoke_hook(
                        "pre_command",
                        json!({
                            "surface": "gateway",
                            "command": canonical,
                            "alias_used": command.trim_start_matches('/'),
                            "args_raw": args,
                            "session_key": key,
                            "platform": event.source.platform.as_str(),
                        }),
                    )
                    .await;
            }
            if command == "/approve" || command == "/deny" {
                self.answer_pending_approval(&key, &platform, &event, &command, &args)
                    .await;
                return;
            }
            if self
                .settings
                .reset_triggers
                .iter()
                .any(|trigger| trigger.eq_ignore_ascii_case(&command))
            {
                self.reset(&key, &platform, &event).await;
                return;
            }
            if command == "/stop" {
                self.stop(&key, &platform, &event).await;
                return;
            }
            if command == "/status" {
                let reply = self.status_reply(&key);
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/model" {
                let reply = self.model_reply(&key, &args);
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/approvals" {
                let reply = self.approvals_reply(&key, &args);
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/help" {
                self.send_reply(&platform, &event, HELP_REPLY).await;
                return;
            }
            if command == "/whoami" {
                let reply = format!(
                    "Platform: {}\nChat: {}\nUser: {}\nSession key: {}",
                    event.source.platform,
                    event.source.chat_type.as_str(),
                    event.source.user_id.as_deref().unwrap_or("?"),
                    key
                );
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/version" {
                let reply = format!("Hermes Agent v{}", env!("CARGO_PKG_VERSION"));
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/rollback" {
                let reply = self.rollback_reply(&key, &args).await;
                self.send_reply(&platform, &event, &reply).await;
                return;
            }
            if command == "/queue" {
                let payload = args.trim().to_owned();
                if payload.is_empty() && event.media.is_empty() {
                    self.send_reply(&platform, &event, QUEUE_USAGE_REPLY).await;
                    return;
                }
                let mut turn_event = event.clone();
                turn_event.text = payload;
                if turn_event.media.is_empty() {
                    turn_event.message_type = MessageType::Text;
                }
                self.admit(key, platform, turn_event, InboundCommand::Queue, resumed)
                    .await;
                return;
            }
            if command == "/steer" {
                let payload = args.trim().to_owned();
                if payload.is_empty() {
                    self.send_reply(&platform, &event, STEER_USAGE_REPLY).await;
                    return;
                }
                // A pending clarify owns the turn and cannot drain steer text until it returns.
                self.release_pending_clarify(&key);
                let mut turn_event = event.clone();
                turn_event.text = payload;
                if turn_event.media.is_empty() {
                    turn_event.message_type = MessageType::Text;
                }
                self.admit(key, platform, turn_event, InboundCommand::Steer, resumed)
                    .await;
                return;
            }
        }
        self.admit(key, platform, event, InboundCommand::Auto, resumed)
            .await;
    }

    fn drop_event(&self, key: &str, event: &MessageEvent, outcome: &str) {
        let _ = self.routes.remove_pending(key, event);
        if let Some(seq) = event.admission_seq {
            let _ = hermes_sqlite::settle_gateway_admission(
                &self.profile_root,
                seq,
                hermes_sqlite::AdmissionStatus::Cancelled,
                Some(outcome),
            );
        }
    }

    async fn apply_reset_policy(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        event: &MessageEvent,
    ) -> Option<String> {
        let policy = &self.settings.session_reset;
        if policy.mode == crate::settings::SessionResetMode::None {
            return None;
        }
        let reset = match self
            .routes
            .reset_for_policy(key, policy, chrono::Local::now())
        {
            Ok(Some(reset)) => reset,
            Ok(None) => return None,
            Err(error) => {
                eprintln!("[gateway] could not apply the session reset policy for {key}: {error}");
                return None;
            }
        };
        self.clarify.clear_session(key);
        self.cancel_session_approvals(key, platform, "auto_reset")
            .await;
        if policy.notify
            && reset.had_activity
            && !policy.excludes_notice(event.source.platform.as_str())
        {
            let notice = format!(
                "◐ Session automatically reset ({}). Conversation history cleared.\nUse /resume to browse and restore a previous session.\nAdjust reset timing in config.yaml under session_reset.",
                policy.reason_text(reset.reason)
            );
            let thread = event.source.thread_id.clone();
            self.send(
                platform,
                &event.source.chat_id,
                &notice,
                None,
                thread.as_deref(),
            )
            .await;
        }
        let _ = self
            .runner
            .invoke_hook(
                "on_session_reset",
                json!({
                    "session_id": reset.current.as_str(),
                    "old_session_id": reset.previous.as_str(),
                    "new_session_id": reset.current.as_str(),
                    "reason": format!("session_reset_{}", reset.reason),
                    "session_key": key,
                    "platform": event.source.platform.as_str(),
                }),
            )
            .await;
        Some(match reset.reason {
            "daily" => "[System note: The user's session was automatically reset by the daily schedule. This is a fresh conversation with no prior context.]".to_owned(),
            _ => "[System note: The user's previous session expired due to inactivity. This is a fresh conversation with no prior context.]".to_owned(),
        })
    }

    fn configured_model_route(&self) -> (Option<String>, Option<String>) {
        let Ok(source) = hermes_config::profile_config::read_config(&self.profile_root) else {
            return (None, None);
        };
        let Ok(config) =
            hermes_config::model::ModelConfig::parse_for_profile(&self.profile_root, &source)
        else {
            return (None, None);
        };
        (config.model, config.provider)
    }

    fn status_reply(&self, key: &str) -> String {
        let (default_model, default_provider) = self.configured_model_route();
        let override_ = self.routes.model_override(key);
        let model = override_
            .as_ref()
            .and_then(|item| item.model.clone())
            .or(default_model)
            .unwrap_or_else(|| "(not configured)".to_owned());
        let provider = override_
            .as_ref()
            .and_then(|item| item.provider.clone())
            .or(default_provider)
            .unwrap_or_else(|| "default".to_owned());
        let session_id = self
            .routes
            .get(key)
            .map_or_else(|| "(none yet)".to_owned(), |id| id.to_string());
        let (running, queued) = {
            let sessions = self.lock_sessions();
            match sessions.get(key) {
                Some(busy) => (true, busy.queue.len()),
                None => (false, 0),
            }
        };
        let state = if running {
            if queued > 0 {
                format!("running ({queued} queued)")
            } else {
                "running".to_owned()
            }
        } else {
            "idle".to_owned()
        };
        let approval_mode = hermes_config::profile_config::read_config(&self.profile_root)
            .ok()
            .and_then(|source| hermes_config::approval::ApprovalPolicy::parse(&source).ok())
            .map_or("smart", |policy| approval_mode_name(policy.mode));
        let pending_approvals = self.approvals.pending_for_session(key).len();
        format!(
            "Session Status\nSession ID: {session_id}\nSession Key: {key}\nModel: {model}\nProvider: {provider}\nState: {state}\nApprovals: {approval_mode} ({pending_approvals} pending)"
        )
    }

    fn model_reply(&self, key: &str, args: &str) -> String {
        let (default_model, default_provider) = self.configured_model_route();
        let existing = self.routes.model_override(key);
        let current_model = existing
            .as_ref()
            .and_then(|item| item.model.clone())
            .or_else(|| default_model.clone())
            .unwrap_or_else(|| "(not configured)".to_owned());
        let current_provider = existing
            .as_ref()
            .and_then(|item| item.provider.clone())
            .or_else(|| default_provider.clone());
        let args = args.trim();
        if args.is_empty() {
            let mut reply = format!("Current model: {current_model}");
            if let Some(provider) = current_provider.as_deref() {
                reply.push_str(&format!(" (provider: {provider})"));
            }
            if existing.is_some() {
                reply.push_str(" [session override]");
            }
            reply.push_str(&format!("\n{MODEL_USAGE_REPLY}"));
            return reply;
        }
        if args.eq_ignore_ascii_case("reset") {
            if let Err(error) = self.routes.set_model_override(key, None) {
                return format!("Failed to save model override: {error}");
            }
            let shown = default_model.unwrap_or_else(|| "(not configured)".to_owned());
            return if existing.is_some() {
                format!("✅ Session model override cleared. Using the default model: {shown}")
            } else {
                format!("No session model override is active. Using the default model: {shown}")
            };
        }
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let mut model: Option<String> = None;
        let mut provider: Option<String> = None;
        let mut index = 0;
        while index < tokens.len() {
            let token = tokens[index];
            if token == "--provider" {
                let Some(value) = tokens.get(index + 1) else {
                    return MODEL_USAGE_REPLY.to_owned();
                };
                provider = Some((*value).to_owned());
                index += 2;
                continue;
            }
            if let Some(value) = token.strip_prefix("--provider=") {
                provider = Some(value.to_owned());
                index += 1;
                continue;
            }
            if token == "--session" {
                index += 1;
                continue;
            }
            if token.starts_with("--") || model.is_some() {
                return MODEL_USAGE_REPLY.to_owned();
            }
            model = Some(token.to_owned());
            index += 1;
        }
        let Some(model) = model.map(|value| value.trim().to_owned()).filter(|value| {
            !value.is_empty() && value.len() <= 200 && !value.contains(['\n', '\r', '\0'])
        }) else {
            return MODEL_USAGE_REPLY.to_owned();
        };
        let provider = provider
            .or_else(|| existing.as_ref().and_then(|item| item.provider.clone()))
            .or(default_provider)
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 80
                    && value
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | ':'))
            });
        let override_ = ModelOverride {
            model: Some(model.clone()),
            provider: provider.clone(),
            base_url: existing.and_then(|item| item.base_url),
        };
        match self.routes.set_model_override(key, Some(override_)) {
            Ok(Some(saved)) => {
                let saved_model = saved.model.unwrap_or(model);
                match saved.provider {
                    Some(provider) => {
                        format!(
                            "✅ Model switched to {saved_model} (provider: {provider}) for this chat."
                        )
                    }
                    None => format!("✅ Model switched to {saved_model} for this chat."),
                }
            }
            Ok(None) => "Failed to save model override: empty override.".to_owned(),
            Err(error) => format!("Failed to save model override: {error}"),
        }
    }

    fn approvals_reply(&self, _key: &str, args: &str) -> String {
        use hermes_config::approval::ApprovalPolicy;
        let requested = args.trim().to_ascii_lowercase();
        if !requested.is_empty() {
            if !matches!(requested.as_str(), "manual" | "smart" | "off") {
                return "Usage: /approvals [manual|smart|off]".to_owned();
            }
            if let Err(error) =
                hermes_config::profile_config::set_approval_mode(&self.profile_root, &requested)
            {
                return format!("Failed to save approval mode: {error:#}");
            }
            let policy = hermes_config::profile_config::read_config(&self.profile_root)
                .ok()
                .and_then(|source| ApprovalPolicy::parse(&source).ok());
            let Some(policy) = policy else {
                return "Failed to load approval mode.".to_owned();
            };
            let effective = approval_mode_name(policy.mode);
            if effective != requested {
                return format!(
                    "Approval mode remains {effective}; the requested value did not become effective."
                );
            }
            return format!("Approval mode: {effective} (persistent profile setting).");
        }
        let mode = hermes_config::profile_config::read_config(&self.profile_root)
            .ok()
            .and_then(|source| ApprovalPolicy::parse(&source).ok())
            .map_or("smart", |policy| approval_mode_name(policy.mode));
        format!("Approval mode: {mode} (persistent profile setting).")
    }

    async fn rollback_reply(&self, key: &str, arg: &str) -> String {
        let profile_root = self.profile_root.clone();
        let rewind_profile = profile_root.clone();
        let session_id = self
            .routes
            .get(key)
            .map(|id| id.to_string())
            .unwrap_or_else(|| key.to_owned());
        let rewind_session = session_id.clone();
        let cwd = std::env::var_os("TERMINAL_CWD")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let arg = arg.to_owned();
        let (mut output, rewind_taken) = tokio::task::spawn_blocking(move || {
            let source = hermes_config::profile_config::read_config(&profile_root)
                .unwrap_or_default();
            let Some(manager) =
                hermes_tools::checkpoints::CheckpointManager::from_profile_config(
                    &profile_root,
                    &source,
                    Some(&session_id),
                )
            else {
                return (
                    "Checkpoints are not enabled.\nEnable in config.yaml:\n```\ncheckpoints:\n  enabled: true\n```".to_owned(),
                    None,
                );
            };
            let cwd = cwd.to_string_lossy().into_owned();
            let tokens: Vec<&str> = arg.split_whitespace().collect();
            let restore_all = tokens.iter().any(|token| {
                matches!(token.to_ascii_lowercase().as_str(), "--all" | "--force")
            });
            let args: Vec<&str> = tokens
                .into_iter()
                .filter(|token| {
                    !matches!(token.to_ascii_lowercase().as_str(), "--all" | "--force")
                })
                .collect();
            if let Some(reason) =
                hermes_tools::checkpoints::unsupported_backend_reason_from_config(&source)
            {
                if args.is_empty() {
                    return (
                        format!(
                            "{reason}\n{}",
                            hermes_tools::checkpoints::format_checkpoint_list(
                                &manager.list_checkpoints(&cwd),
                                &cwd
                            )
                        ),
                        None,
                    );
                }
                return (reason, None);
            }
            if args.is_empty() {
                return (
                    hermes_tools::checkpoints::format_checkpoint_list(
                        &manager.list_checkpoints(&cwd),
                        &cwd,
                    ),
                    None,
                );
            }
            if args[0].eq_ignore_ascii_case("diff") {
                if args.len() < 2 {
                    return ("Usage: /rollback diff <N>".to_owned(), None);
                }
                let checkpoints = manager.list_checkpoints(&cwd);
                if checkpoints.is_empty() {
                    return (format!("No checkpoints found for {cwd}"), None);
                }
                let hash = match hermes_tools::checkpoints::resolve_checkpoint_ref(
                    &checkpoints,
                    args[1],
                ) {
                    Ok(hash) => hash,
                    Err(error) => return (error, None),
                };
                let result = manager.diff(&cwd, &hash);
                if !result.success {
                    return (
                        format!(
                            "\u{274c} {}",
                            result.error.unwrap_or_else(|| "Could not generate diff".into())
                        ),
                        None,
                    );
                }
                if result.stat.is_empty() && result.diff.is_empty() {
                    return ("No changes since this checkpoint.".to_owned(), None);
                }
                let mut output = String::new();
                if !result.stat.is_empty() {
                    output.push_str(&result.stat);
                    output.push('\n');
                }
                if !result.diff.is_empty() {
                    let lines: Vec<&str> = result.diff.lines().collect();
                    output.push_str(&lines[..lines.len().min(80)].join("\n"));
                }
                return (output.trim().to_owned(), None);
            }
            let checkpoints = manager.list_checkpoints(&cwd);
            if checkpoints.is_empty() {
                return (format!("No checkpoints found for {cwd}"), None);
            }
            let hash = match hermes_tools::checkpoints::resolve_checkpoint_ref(
                &checkpoints,
                args[0],
            ) {
                Ok(hash) => hash,
                Err(error) => return (error, None),
            };
            let file_path = args.get(1).copied();
            let safe = !restore_all && file_path.is_none();
            let taken = if file_path.is_none() {
                hermes_tools::checkpoints::checkpoint_taken_at(&manager, &cwd, &hash)
            } else {
                None
            };
            let result = manager.restore(&cwd, &hash, file_path, safe);
            if !result.success {
                return (
                    format!(
                        "\u{274c} {}",
                        result.error.unwrap_or_else(|| "Restore failed".into())
                    ),
                    None,
                );
            }
            let restored_to = result.restored_to.unwrap_or_default();
            let reason = result.reason.unwrap_or_default();
            let mut output = match file_path {
                Some(file) => format!(
                    "\u{2705} Restored {file} from checkpoint {restored_to}: {reason}"
                ),
                None => format!("Restored to checkpoint {restored_to}: {reason}"),
            };
            output.push_str("\nA pre-rollback snapshot was saved automatically.");
            for (field, label) in [
                (&result.skipped_user_edits, "\u{21b7} Kept your hand-edits"),
                (
                    &result.skipped_oversize,
                    "\u{21b7} Kept (too large for checkpoints, no stored copy to revert to)",
                ),
                (&result.failed_deletes, "\u{26a0}\u{fe0f} Could not remove (left in place)"),
            ] {
                if let Some(files) = field.as_ref().filter(|files| !files.is_empty()) {
                    let mut shown = files
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    if files.len() > 5 {
                        shown.push_str(&format!(" (+{} more)", files.len() - 5));
                    }
                    output.push('\n');
                    output.push_str(&format!("{label}: {shown}"));
                    if label.contains("hand-edits") {
                        output.push_str("\nUse /rollback <N> --all to restore those too.");
                    }
                }
            }
            let rewind_taken = file_path.is_none().then_some(taken);
            (output, rewind_taken)
        })
        .await
        .unwrap_or_else(|_| (TURN_ERROR_REPLY.to_owned(), None));
        if let Some(taken) = rewind_taken
            && let Some(removed) =
                rewind_after_rollback(&rewind_profile, &rewind_session, taken).await
            && removed > 0
        {
            output.push_str(&format!(
                "\nChat turn undone to match restored file state ({removed} message(s))."
            ));
        }
        output
    }

    async fn send_reply(&self, platform: &Arc<dyn Platform>, event: &MessageEvent, text: &str) {
        let thread = event.source.thread_id.clone();
        self.send(
            platform,
            &event.source.chat_id,
            text,
            None,
            thread.as_deref(),
        )
        .await;
    }

    fn record_admission(
        &self,
        key: &str,
        event: &mut MessageEvent,
        resumed: bool,
    ) -> AdmissionRecord {
        if resumed && event.admission_seq.is_some() {
            return AdmissionRecord::Proceed(event.admission_seq);
        }
        let mut probe = event.clone();
        probe.admission_seq = None;
        let Ok(payload) = serde_json::to_string(&probe) else {
            return AdmissionRecord::Proceed(event.admission_seq);
        };
        match hermes_sqlite::admit_gateway_admission(
            &self.profile_root,
            key,
            event.message_id.as_deref(),
            &payload,
        ) {
            Ok(hermes_sqlite::AdmissionDecision::Admitted { admission, created }) => {
                if !created && !resumed {
                    // Exact duplicate of an active delivery: the first copy owns the FIFO slot.
                    return AdmissionRecord::Dropped;
                }
                event.admission_seq = Some(admission.seq);
                AdmissionRecord::Proceed(Some(admission.seq))
            }
            Ok(hermes_sqlite::AdmissionDecision::Conflict { .. }) => {
                AdmissionRecord::Reply(ALREADY_ADMITTED_REPLY)
            }
            Ok(hermes_sqlite::AdmissionDecision::QueueFull) => {
                AdmissionRecord::Reply(QUEUE_FULL_REPLY)
            }
            Err(error) => {
                eprintln!("[gateway] could not persist the admission for {key}: {error:#}");
                AdmissionRecord::Proceed(event.admission_seq)
            }
        }
    }

    async fn admit(
        self: &Arc<Self>,
        key: String,
        platform: Arc<dyn Platform>,
        mut event: MessageEvent,
        command: InboundCommand,
        resumed: bool,
    ) {
        match self.record_admission(&key, &mut event, resumed) {
            AdmissionRecord::Proceed(seq) => {
                event.admission_seq = seq;
            }
            AdmissionRecord::Dropped => return,
            AdmissionRecord::Reply(reply) => {
                self.send_reply(&platform, &event, reply).await;
                return;
            }
        }
        let now = Instant::now();
        let mut interrupted = false;
        let admission = {
            let mut sessions = self.lock_sessions();
            if let Some(busy) = sessions.get_mut(&key) {
                if resumed {
                    busy.queue.push_back(event.clone());
                    Admission::Queued {
                        ack: None,
                        depth: busy.queue.len(),
                    }
                } else {
                    let wants_steer = match command {
                        InboundCommand::Steer => true,
                        InboundCommand::Auto => self.settings.busy_input_mode == BusyMode::Steer,
                        InboundCommand::Queue => false,
                    };
                    let text_only = event.media.is_empty() && !event.text.trim().is_empty();
                    if wants_steer && text_only && busy.steer.push(&event.text) {
                        busy.steered.push(event.clone());
                        let due = command == InboundCommand::Steer
                            || busy
                                .last_ack
                                .is_none_or(|last| now.duration_since(last) >= BUSY_ACK_DEBOUNCE);
                        if due {
                            busy.last_ack = Some(now);
                        }
                        Admission::Steered {
                            ack: due.then(|| {
                                if command == InboundCommand::Steer {
                                    STEER_COMMAND_ACK.to_owned()
                                } else {
                                    busy_ack(BusyMode::Steer, now.duration_since(busy.started))
                                }
                            }),
                        }
                    } else {
                        busy.queue.push_back(event.clone());
                        let interrupt = command == InboundCommand::Auto
                            && self.settings.busy_input_mode == BusyMode::Interrupt;
                        if interrupt {
                            interrupted = true;
                            busy.cancel.cancel();
                        }
                        let depth = busy.queue.len();
                        let ack = if command == InboundCommand::Queue {
                            busy.last_ack = Some(now);
                            Some(QUEUE_COMMAND_ACK.to_owned())
                        } else if command == InboundCommand::Steer {
                            busy.last_ack = Some(now);
                            Some(STEER_QUEUED_REPLY.to_owned())
                        } else {
                            let due = busy
                                .last_ack
                                .is_none_or(|last| now.duration_since(last) >= BUSY_ACK_DEBOUNCE);
                            if due {
                                busy.last_ack = Some(now);
                            }
                            due.then(|| {
                                busy_ack(
                                    self.settings.busy_input_mode,
                                    now.duration_since(busy.started),
                                )
                            })
                        };
                        Admission::Queued { ack, depth }
                    }
                }
            } else {
                sessions.insert(
                    key.clone(),
                    Busy {
                        cancel: CancellationToken::new(),
                        queue: VecDeque::new(),
                        started: now,
                        last_ack: None,
                        steer: SteerQueue::default(),
                        steered: Vec::new(),
                    },
                );
                Admission::Started
            }
        };
        if interrupted {
            self.cancel_session_approvals(&key, &platform, "interrupted")
                .await;
        }
        if let Err(error) = self
            .routes
            .record_source(&key, &event.source, self.profile.as_deref())
        {
            eprintln!("[gateway] could not record the route source for {key}: {error}");
        }
        if let Err(error) = self.routes.append_pending(&key, &event) {
            eprintln!("[gateway] could not persist the pending event for {key}: {error}");
        }
        match admission {
            Admission::Started => {
                self.lifecycle.queue_depth(&key, &event.source, 1);
                let router = self.clone();
                self.tasks.spawn(async move {
                    router.drive(key, platform, event).await;
                });
            }
            Admission::Queued { ack, depth } => {
                self.lifecycle.queue_depth(&key, &event.source, depth);
                if let Some(text) = ack {
                    self.send_reply(&platform, &event, &text).await;
                }
            }
            Admission::Steered { ack } => {
                if let Some(text) = ack {
                    self.send_reply(&platform, &event, &text).await;
                }
            }
        }
    }

    async fn stop(&self, key: &str, platform: &Arc<dyn Platform>, event: &MessageEvent) {
        self.clarify.clear_session(key);
        self.cancel_session_approvals(key, platform, "stopped")
            .await;
        let was_active = {
            let mut sessions = self.lock_sessions();
            match sessions.get_mut(key) {
                Some(busy) => {
                    busy.queue.clear();
                    busy.steered.clear();
                    busy.steer.drain();
                    busy.cancel.cancel();
                    true
                }
                None => false,
            }
        };
        if was_active {
            self.runner
                .invoke_hook(
                    "agent_loop_stopped",
                    json!({
                        "session_key": key,
                        "platform": event.source.platform.as_str(),
                        "reason": "user_stop",
                        "invalidation_reason": "stop",
                    }),
                )
                .await;
        }
        let _ = self.routes.clear_pending(key);
        if let Err(error) =
            hermes_sqlite::cancel_gateway_admissions(&self.profile_root, key, "stopped")
        {
            eprintln!("[gateway] could not cancel admissions for {key}: {error:#}");
        }
        self.send_reply(platform, event, STOP_REPLY).await;
    }

    /// Cancel pending approvals for a session and retire their cards fail-closed.
    async fn cancel_session_approvals(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        reason: &str,
    ) {
        let retired = self.approvals.clear_session(key, reason);
        for pending in retired {
            platform
                .retire_approval_card(&pending.request_id, APPROVAL_CANCELLED_NOTICE)
                .await;
        }
    }

    /// Resolve pending approvals from a typed `/approve` or `/deny` reply.
    async fn answer_pending_approval(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        event: &MessageEvent,
        command: &str,
        args: &str,
    ) {
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let (resolve_all, choice, reason) = if command == "/approve" {
            let resolve_all = tokens.iter().any(|token| token.eq_ignore_ascii_case("all"));
            let choice = if tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case("always"))
            {
                hermes_runtime::approval::PromptChoice::Always
            } else if tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case("session"))
            {
                hermes_runtime::approval::PromptChoice::Session
            } else {
                hermes_runtime::approval::PromptChoice::Once
            };
            (resolve_all, choice, None)
        } else {
            let trimmed = args.trim();
            let (resolve_all, reason_raw) = if tokens
                .first()
                .is_some_and(|token| token.eq_ignore_ascii_case("all"))
            {
                (true, trimmed[tokens[0].len()..].trim())
            } else {
                (false, trimmed)
            };
            let reason: String = reason_raw.chars().take(280).collect();
            (
                resolve_all,
                hermes_runtime::approval::PromptChoice::Deny,
                (!reason.trim().is_empty()).then_some(reason),
            )
        };
        let actor = event.source.user_id.as_deref().unwrap_or_default();
        let resolved =
            match self
                .approvals
                .resolve_for_actor(key, None, resolve_all, choice, actor, &[], true)
            {
                Ok(resolved) => resolved,
                Err(refusal) => {
                    self.send_reply(platform, event, &refusal.text()).await;
                    return;
                }
            };
        if resolved.is_empty() {
            let reply = if command == "/approve" {
                "No pending command to approve."
            } else {
                "No pending command to deny."
            };
            self.send_reply(platform, event, reply).await;
            return;
        }
        let count = resolved.len();
        let notice = match choice {
            hermes_runtime::approval::PromptChoice::Once => "✅ Approved once".to_owned(),
            hermes_runtime::approval::PromptChoice::Session => "✅ Approved for session".to_owned(),
            hermes_runtime::approval::PromptChoice::Always => "✅ Approved permanently".to_owned(),
            hermes_runtime::approval::PromptChoice::Deny => match reason.as_deref() {
                Some(reason) => format!("❌ Denied: {reason}"),
                None => "❌ Denied".to_owned(),
            },
            hermes_runtime::approval::PromptChoice::TimedOut
            | hermes_runtime::approval::PromptChoice::Unavailable => "❌ Denied".to_owned(),
        };
        for pending in &resolved {
            platform
                .retire_approval_card(&pending.request_id, &notice)
                .await;
        }
        let reply = if command == "/approve" {
            match (choice, count > 1) {
                (hermes_runtime::approval::PromptChoice::Session, true) => format!(
                    "✅ Commands approved (pattern approved for this session) ({count} commands). The agent is resuming..."
                ),
                (hermes_runtime::approval::PromptChoice::Session, false) => {
                    "✅ Command approved (pattern approved for this session). The agent is resuming..."
                        .to_owned()
                }
                (hermes_runtime::approval::PromptChoice::Always, true) => format!(
                    "✅ Commands approved (pattern approved permanently) ({count} commands). The agent is resuming..."
                ),
                (hermes_runtime::approval::PromptChoice::Always, false) => {
                    "✅ Command approved (pattern approved permanently). The agent is resuming..."
                        .to_owned()
                }
                (_, true) => format!(
                    "✅ Commands approved ({count} commands). The agent is resuming..."
                ),
                _ => "✅ Command approved. The agent is resuming...".to_owned(),
            }
        } else if let Some(reason) = reason.as_deref() {
            if count > 1 {
                format!(
                    "❌ Commands denied ({count} commands). Reason relayed to the agent: \"{reason}\""
                )
            } else {
                format!("❌ Command denied. Reason relayed to the agent: \"{reason}\"")
            }
        } else if count > 1 {
            format!("❌ Commands denied ({count} commands).")
        } else {
            "❌ Command denied.".to_owned()
        };
        self.send_reply(platform, event, &reply).await;
    }

    /// Withdraw a pending clarify so a command that needs the turn (steer) can land.
    fn release_pending_clarify(&self, key: &str) {
        if let Some(pending) = self.clarify.get_pending_for_session(key, true) {
            let _ = self
                .clarify
                .resolve_gateway_clarify(&pending.clarify_id, CANCELLED);
        }
    }

    /// Feed a typed gateway reply to the session's pending clarify. Returns true when the
    /// message was consumed (resolved, or a retryable bad selection); free prose withdraws the
    /// prompt and falls through so the message takes over the turn.
    async fn intercept_clarify(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        event: &MessageEvent,
    ) -> bool {
        let Some(pending) = self.clarify.get_pending_for_session(key, true) else {
            return false;
        };
        let actor = event.source.user_id.as_deref().unwrap_or_default();
        // The sender was already authorized by the router; another admitted chat member is not
        // the requester unless the prompt's approver policy allows them.
        if pending.refusal(actor, &[], true).is_some() {
            return false;
        }
        match self
            .clarify
            .attempt_text_response(&pending.clarify_id, &event.text)
        {
            TextOutcome::Resolved => {
                platform
                    .retire_clarify_card(&pending.clarify_id, "[clarify answered]")
                    .await;
                true
            }
            TextOutcome::RejectedSelection => {
                eprintln!(
                    "[gateway] retained pending clarify after invalid selection (session={key}, id={})",
                    pending.clarify_id
                );
                true
            }
            TextOutcome::RejectedProse => {
                if self
                    .clarify
                    .resolve_gateway_clarify(&pending.clarify_id, CANCELLED)
                {
                    eprintln!(
                        "[gateway] withdrew pending clarify for free prose (session={key}, id={})",
                        pending.clarify_id
                    );
                }
                platform
                    .retire_clarify_card(&pending.clarify_id, "[clarify cancelled]")
                    .await;
                false
            }
            TextOutcome::NoPending => false,
        }
    }

    /// Run the session's turns one after another until its queue is empty.
    async fn drive(self: Arc<Self>, key: String, platform: Arc<dyn Platform>, first: MessageEvent) {
        let mut next = Some(first);
        while let Some(event) = next {
            if self.shutdown.is_cancelled() {
                break;
            }
            let (cancel, steer, queued_for_turn) = {
                let mut sessions = self.lock_sessions();
                let Some(busy) = sessions.get_mut(&key) else {
                    return;
                };
                busy.cancel = self.shutdown.child_token();
                busy.started = Instant::now();
                (busy.cancel.clone(), busy.steer.clone(), busy.queue.len())
            };
            let completed = self
                .run_turn(&key, &platform, &event, cancel, steer, queued_for_turn)
                .await;
            let cancelled_by_shutdown = !completed && self.shutdown.is_cancelled();
            if cancelled_by_shutdown {
                // Keep the active and queued events durable for boot auto-resume.
                let mut sessions = self.lock_sessions();
                sessions.remove(&key);
                drop(sessions);
                self.lifecycle.remove_session(&key);
                break;
            }
            let (consumed_steered, steered_events) = {
                let mut sessions = self.lock_sessions();
                let Some(busy) = sessions.get_mut(&key) else {
                    break;
                };
                let leftover = busy.steer.drain();
                let steered = std::mem::take(&mut busy.steered);
                if leftover.is_some() {
                    for steered_event in &steered {
                        busy.queue.push_back(steered_event.clone());
                    }
                }
                (leftover.is_none(), steered)
            };
            if consumed_steered {
                for steered_event in &steered_events {
                    let _ = self.routes.remove_pending(&key, steered_event);
                    if let Some(seq) = steered_event.admission_seq {
                        let _ = hermes_sqlite::settle_gateway_admission(
                            &self.profile_root,
                            seq,
                            hermes_sqlite::AdmissionStatus::Done,
                            Some("steered"),
                        );
                    }
                }
            }
            let _ = self.routes.remove_pending(&key, &event);
            let next_event = {
                let mut sessions = self.lock_sessions();
                match sessions
                    .get_mut(&key)
                    .and_then(|busy| busy.queue.pop_front())
                {
                    Some(event) if !self.shutdown.is_cancelled() => Some(event),
                    _ => {
                        sessions.remove(&key);
                        None
                    }
                }
            };
            match next_event {
                Some(next_event) => {
                    let depth = self
                        .lock_sessions()
                        .get(&key)
                        .map_or(1, |busy| busy.queue.len() + 1);
                    self.lifecycle.queue_depth(&key, &next_event.source, depth);
                    next = Some(next_event);
                }
                None => {
                    self.lifecycle.remove_session(&key);
                    next = None;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        event: &MessageEvent,
        cancel: CancellationToken,
        steer: SteerQueue,
        queued_for_turn: usize,
    ) -> bool {
        let source = &event.source;
        let thread = source.thread_id.as_deref();
        if let Some(seq) = event.admission_seq {
            let _ = hermes_sqlite::mark_gateway_admission_running(&self.profile_root, seq);
        }
        let conversation = bot_conversation(self.profile.as_deref(), source);
        let session_id = match self.routes.get_or_create(key) {
            Ok(id) => id,
            Err(error) => {
                eprintln!("[gateway] could not record the session route for {key}: {error}");
                self.send(platform, &source.chat_id, TURN_ERROR_REPLY, None, thread)
                    .await;
                self.bot_loop.settle_turn(
                    &conversation,
                    &BotTurnResult {
                        failed: true,
                        failure_reason: Some("turn_error".to_owned()),
                        ..BotTurnResult::default()
                    },
                );
                if let Some(seq) = event.admission_seq
                    && !self.shutdown.is_cancelled()
                {
                    let _ = hermes_sqlite::settle_gateway_admission(
                        &self.profile_root,
                        seq,
                        hermes_sqlite::AdmissionStatus::Done,
                        Some("failed"),
                    );
                }
                return true;
            }
        };
        let identity = hermes_sqlite::GatewaySessionIdentity {
            session_key: key.to_owned(),
            platform: source.platform.to_string(),
            chat_id: source.chat_id.clone(),
            chat_type: source.chat_type.as_str().to_owned(),
            thread_id: source.thread_id.clone().filter(|id| !id.is_empty()),
            user_id: source.user_id.clone().filter(|id| !id.is_empty()),
            profile: self.profile.clone(),
        };
        if let Err(error) = hermes_sqlite::record_gateway_session_identity(
            &self.profile_root,
            session_id.as_str(),
            &identity,
        ) {
            eprintln!("[gateway] could not record session identity for {key}: {error}");
        }
        // Upstream `post_gateway_admission`: once per admitted message inside the claimed
        // session slot, before the agent turn. `{"action":"handled","reply":...}` consumes it.
        let admission_results = self
            .runner
            .invoke_hook(
                "post_gateway_admission",
                json!({
                    "session_key": key,
                    "session_id": session_id.as_str(),
                    "platform": source.platform.as_str(),
                    "source": source_hook_payload(source),
                    "message_id": event.message_id,
                    "text": event.text,
                    "message_type": format!("{:?}", event.message_type).to_ascii_lowercase(),
                }),
            )
            .await;
        for result in admission_results {
            let Some(object) = result.as_object() else {
                continue;
            };
            if object.get("action").and_then(serde_json::Value::as_str) == Some("handled") {
                if let Some(reply) = object
                    .get("reply")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|reply| !reply.is_empty())
                {
                    self.send(
                        platform,
                        &source.chat_id,
                        reply,
                        event.message_id.as_deref(),
                        thread,
                    )
                    .await;
                }
                if let Some(seq) = event.admission_seq
                    && !self.shutdown.is_cancelled()
                {
                    let _ = hermes_sqlite::settle_gateway_admission(
                        &self.profile_root,
                        seq,
                        hermes_sqlite::AdmissionStatus::Done,
                        Some("handled"),
                    );
                }
                return true;
            }
        }
        self.lifecycle
            .turn_started(key, session_id.as_str(), source, queued_for_turn);
        let clarify: Option<Arc<dyn hermes_tools::clarify::ClarifyPrompt>> =
            Some(Arc::new(MessagingClarifyPrompt {
                registry: Arc::clone(&self.clarify),
                platform: Arc::clone(platform),
                session_key: key.to_owned(),
                source: (*source).clone(),
                authority: authority_for_source(&self.profile_root, source),
                timeout: clarify_timeout_for_profile(&self.profile_root),
                cancel: cancel.clone(),
            }));
        let approval: Option<Arc<dyn hermes_runtime::approval::ApprovalPrompt>> =
            Some(Arc::new(MessagingApprovalPrompt {
                registry: Arc::clone(&self.approvals),
                platform: Arc::clone(platform),
                session_key: key.to_owned(),
                source: (*source).clone(),
                authority: approval_authority_for_source(&self.profile_root, source),
                timeout: approval_timeout_for_profile(&self.profile_root),
                cancel: cancel.clone(),
            }));
        let turn_text = inbound_context::prepare_inbound_text(event, source);
        let request = TurnRequest {
            platform: source.platform.clone(),
            session_id,
            text: turn_text,
            cancel: cancel.clone(),
            steer,
            clarify,
            approval,
            session_key: Some(key.to_owned()),
            model_override: self.routes.model_override(key),
            channel_prompt: event.channel_prompt.clone(),
        };
        platform.on_processing_start(event).await;
        let typing_metadata = thread.map(|thread| json!({"thread_id": thread}));
        let turn = self.runner.run_with_source(request, Some(source.clone()));
        tokio::pin!(turn);
        let result = loop {
            if let Err(error) = platform
                .send_typing_in(&source.chat_id, typing_metadata.as_ref())
                .await
            {
                eprintln!("[gateway] typing indicator failed: {error:#}");
            }
            tokio::select! {
                result = &mut turn => break result,
                () = tokio::time::sleep(TYPING_REFRESH) => {}
            }
        };
        let mut success = true;
        let mut cancelled = false;
        let mut failure_message: Option<String> = None;
        match result {
            Ok(reply) if reply.trim().is_empty() => {}
            Ok(reply) => {
                self.send(
                    platform,
                    &source.chat_id,
                    &reply,
                    event.message_id.as_deref(),
                    thread,
                )
                .await;
                if source.is_bot
                    && !reply.trim().is_empty()
                    && let Some(user_id) = source.user_id.as_deref().filter(|id| !id.is_empty())
                {
                    self.bot_loop.note_reply(&conversation, user_id);
                }
            }
            Err(_) if cancel.is_cancelled() => {
                success = false;
                cancelled = true;
            }
            Err(error) => {
                success = false;
                let message = format!("{error:#}");
                failure_message = Some(message.clone());
                eprintln!("[gateway] turn failed for {key}: {message}");
                self.send(platform, &source.chat_id, TURN_ERROR_REPLY, None, thread)
                    .await;
            }
        }
        let bot_result = if cancelled {
            BotTurnResult {
                interrupted: true,
                ..BotTurnResult::default()
            }
        } else if success {
            BotTurnResult::completed()
        } else {
            BotTurnResult::from_error_message(failure_message.as_deref().unwrap_or_default())
        };
        self.bot_loop.settle_turn(&conversation, &bot_result);
        let stale = self.approvals.clear_session(key, "turn ended");
        for pending in stale {
            platform
                .retire_approval_card(&pending.request_id, APPROVAL_CANCELLED_NOTICE)
                .await;
        }
        platform.on_processing_complete(event, success).await;
        self.lifecycle.turn_finished(key, queued_for_turn);
        if let Some(seq) = event.admission_seq
            && !self.shutdown.is_cancelled()
        {
            let (status, outcome) = if success {
                (hermes_sqlite::AdmissionStatus::Done, "completed")
            } else if cancelled {
                (hermes_sqlite::AdmissionStatus::Cancelled, "cancelled")
            } else {
                (hermes_sqlite::AdmissionStatus::Done, "failed")
            };
            let _ = hermes_sqlite::settle_gateway_admission(
                &self.profile_root,
                seq,
                status,
                Some(outcome),
            );
        }
        !cancelled
    }

    async fn reset(&self, key: &str, platform: &Arc<dyn Platform>, event: &MessageEvent) {
        self.clarify.clear_session(key);
        self.cancel_session_approvals(key, platform, "reset").await;
        {
            let mut sessions = self.lock_sessions();
            if let Some(busy) = sessions.get_mut(key) {
                busy.queue.clear();
                busy.steered.clear();
                busy.steer.drain();
                busy.cancel.cancel();
            }
        }
        let _ = self.routes.clear_pending(key);
        if let Err(error) =
            hermes_sqlite::cancel_gateway_admissions(&self.profile_root, key, "reset")
        {
            eprintln!("[gateway] could not cancel admissions for {key}: {error:#}");
        }
        let thread = event.source.thread_id.as_deref();
        let (text, reset_ids) = match self.routes.reset(key) {
            Ok((new_id, previous)) => (
                if previous.is_some() {
                    RESET_EXISTING_REPLY
                } else {
                    RESET_NEW_REPLY
                },
                Some((new_id, previous)),
            ),
            Err(error) => {
                eprintln!("[gateway] could not reset the session for {key}: {error}");
                (TURN_ERROR_REPLY, None)
            }
        };
        if let Some((new_id, previous)) = reset_ids {
            if let Some(old_id) = previous.as_ref() {
                let _ = self
                    .runner
                    .invoke_hook(
                        "on_session_finalize",
                        json!({
                            "session_id": old_id.as_str(),
                            "platform": event.source.platform.as_str(),
                            "reason": "new_session",
                        }),
                    )
                    .await;
            }
            let _ = self
                .runner
                .invoke_hook(
                    "on_session_reset",
                    json!({
                        "session_id": new_id.as_str(),
                        "old_session_id": previous.as_ref().map(|id| id.as_str()),
                        "new_session_id": new_id.as_str(),
                        "reason": "new_session",
                        "session_key": key,
                        "platform": event.source.platform.as_str(),
                    }),
                )
                .await;
        }
        self.send(platform, &event.source.chat_id, text, None, thread)
            .await;
    }

    async fn unauthorized(
        &self,
        platform: &Arc<dyn Platform>,
        names: &AuthzNames,
        source: &SessionSource,
    ) {
        let platform_name = source.platform.to_string();
        let Some(user_id) = source.user_id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        if source.chat_type != ChatType::Dm || source.is_bot {
            eprintln!("[gateway] Unauthorized user: {user_id} on {platform_name}");
            return;
        }
        let env = self.env.clone();
        match unauthorized_dm_behavior(&self.settings, &platform_name, names, &|name| env(name)) {
            DmBehavior::Pair => {
                eprintln!("[gateway] Unauthorized user: {user_id} on {platform_name}");
                self.offer_pairing_code(platform, source, &platform_name, &user_id)
                    .await;
            }
            DmBehavior::Decline => {
                eprintln!("[gateway] Unauthorized user: {user_id} on {platform_name}");
                let Some(store) = self.pairing.clone() else {
                    return;
                };
                if store.has_recent_decline(&platform_name, &user_id) {
                    return;
                }
                let (name, user) = (platform_name.clone(), user_id.clone());
                let stamped =
                    tokio::task::spawn_blocking(move || store.record_decline(&name, &user)).await;
                if !matches!(stamped, Ok(Ok(()))) {
                    eprintln!(
                        "[gateway] could not record an unauthorized-DM decline on {platform_name}"
                    );
                    return;
                }
                self.send(
                    platform,
                    &source.chat_id,
                    self.settings.decline_message(),
                    None,
                    None,
                )
                .await;
            }
            DmBehavior::Ignore => {
                let hint = owner_hint(&platform_name, source, names, &self.profile_root);
                eprintln!("[gateway] Unauthorized user (ignored): {hint}");
                self.notify_owner_ignored(platform, source, &platform_name, &hint)
                    .await;
            }
        }
    }

    /// Post the first ignored-DM hint per sender to the platform's home channel (never to the
    /// stranger); silent when no home channel is configured or the DM itself is the home chat.
    async fn notify_owner_ignored(
        &self,
        platform: &Arc<dyn Platform>,
        source: &SessionSource,
        platform_name: &str,
        hint: &str,
    ) {
        let Some(user_id) = source.user_id.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        let first_time = {
            let mut notices = self
                .owner_notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            notices.first_time(platform_name, user_id)
        };
        if !first_time {
            return;
        }
        let Some(home) = self.settings.home_channel(platform_name) else {
            return;
        };
        if home.chat_id == source.chat_id {
            return;
        }
        self.send(
            platform,
            &home.chat_id,
            &format!("⚠️ {hint}"),
            None,
            home.thread_id.as_deref(),
        )
        .await;
    }

    async fn offer_pairing_code(
        &self,
        platform: &Arc<dyn Platform>,
        source: &SessionSource,
        platform_name: &str,
        user_id: &str,
    ) {
        let Some(store) = self.pairing.clone() else {
            eprintln!("[gateway] Cannot offer a pairing code on {platform_name}: no pairing store");
            return;
        };
        // Every pairing response is rate-limited, so a burst of DMs gets one answer.
        if store.is_rate_limited(platform_name, user_id) {
            return;
        }
        let (name, user) = (platform_name.to_owned(), user_id.to_owned());
        let display = source.user_name.clone().unwrap_or_default();
        let generator = store.clone();
        let code = match tokio::task::spawn_blocking(move || {
            generator.generate_code(&name, &user, &display)
        })
        .await
        {
            Ok(Ok(code)) => code,
            _ => {
                eprintln!("[gateway] Could not record a pairing code on {platform_name}");
                return;
            }
        };
        let reply = match &code {
            Some(code) => pairing::code_reply(platform_name, code, &pairing::profile_arg(&store)),
            None => pairing::RATE_LIMITED_REPLY.to_owned(),
        };
        self.send(platform, &source.chat_id, &reply, None, None)
            .await;
        if code.is_none()
            && let Err(error) = store.record_rate_limit(platform_name, user_id)
        {
            eprintln!("[gateway] could not record a pairing rate limit: {error}");
        }
    }

    /// Send `text`, split to the platform's limit; only the first chunk replies to `reply_to`.
    /// Markdown/HTML image tags are extracted and delivered through `send_multiple_images`
    /// (upstream `extract_images` + `_send_image_batch`); known-dead targets short-circuit.
    async fn send(
        &self,
        platform: &Arc<dyn Platform>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
        thread_id: Option<&str>,
    ) {
        let platform_name = platform.id().to_string();
        if let Some(registry) = self.dead_targets.as_deref()
            && registry.is_dead(&platform_name, Some(chat_id))
        {
            eprintln!("[gateway] skipping send to dead target {platform_name}:{chat_id}");
            return;
        }
        let metadata = thread_id.map(|thread| json!({"thread_id": thread}));
        let (images, cleaned) = outbound::extract_images(text);
        let mut send_error: Option<String> = None;
        if !images.is_empty() {
            let result = platform
                .send_multiple_images(chat_id, &images, metadata.as_ref())
                .await;
            if result.success {
                eprintln!(
                    "[gateway] {} delivered {} extracted image(s) to {chat_id}",
                    platform.id(),
                    images.len()
                );
            } else {
                let detail = result.error.as_deref().unwrap_or("image send failed");
                eprintln!("[gateway] {} image send failed: {detail}", platform.id());
                if let Some(registry) = self.dead_targets.as_deref() {
                    crate::dead_targets::record_send_outcome(
                        registry,
                        &platform_name,
                        chat_id,
                        Some(detail),
                    );
                }
                send_error = Some(detail.to_owned());
            }
            if cleaned.trim().is_empty() {
                return;
            }
        }
        let text = if images.is_empty() {
            text
        } else {
            cleaned.as_str()
        };
        let capabilities = platform.capabilities();
        let unit = capabilities.length_unit;
        let chunks = match capabilities.max_message_length {
            Some(limit) => chunk_markdown_message_with(text, limit, |part| unit.measure(part)),
            None => vec![text.to_owned()],
        };
        for (index, chunk) in chunks.iter().enumerate() {
            let reply_to = if index == 0 { reply_to } else { None };
            let result = platform
                .send(chat_id, chunk, reply_to, metadata.as_ref())
                .await;
            if !result.success {
                let detail = result.error.as_deref().unwrap_or("unknown error");
                eprintln!("[gateway] {} send failed: {detail}", platform.id());
                if let Some(registry) = self.dead_targets.as_deref() {
                    crate::dead_targets::record_send_outcome(
                        registry,
                        &platform_name,
                        chat_id,
                        Some(detail),
                    );
                }
                send_error = Some(detail.to_owned());
                // Keep the recorded outcome (dead-target classification) and return early.
                if let Some(registry) = self.dead_targets.as_deref() {
                    crate::dead_targets::record_send_outcome(
                        registry,
                        &platform_name,
                        chat_id,
                        Some(detail),
                    );
                }
                let _ = send_error;
                return;
            }
        }
        if let Some(registry) = self.dead_targets.as_deref() {
            crate::dead_targets::record_send_outcome(
                registry,
                &platform_name,
                chat_id,
                send_error.as_deref(),
            );
        }
    }
}

#[cfg(test)]
mod plugin_hooks_tests;

/// Whole-tree `/rollback` chat rewind for a messaging session: drop the newest user turn and
/// everything after it when the checkpoint was taken at/after that turn started.
async fn rewind_after_rollback(
    profile_root: &Path,
    session_id: &str,
    taken: Option<(f64, bool)>,
) -> Option<usize> {
    let Ok(id) = session_id.parse::<SessionId>() else {
        return None;
    };
    let rows = hermes_sqlite::session_export_messages(profile_root.to_path_buf(), id.clone())
        .await
        .ok()?;
    let mut stamps = Vec::with_capacity(rows.len());
    let mut user_indices = Vec::new();
    for row in &rows {
        let Ok(message) = serde_json::from_str::<hermes_contracts::Message>(&row.payload) else {
            continue;
        };
        if matches!(message, hermes_contracts::Message::User { .. }) {
            user_indices.push(stamps.len());
        }
        stamps.push(hermes_tools::checkpoints::UndoMessageStamp {
            timestamp: row.timestamp,
            compaction_summary: false,
        });
    }
    if !hermes_tools::checkpoints::rollback_rewinds_newest_turn(&stamps, &user_indices, taken) {
        return Some(0);
    }
    let mut sqlite = hermes_sqlite::SqliteSession::open(profile_root.to_path_buf(), id, true)
        .await
        .ok()?;
    let result = sqlite
        .rewind_user_turns(1)
        .await
        .ok()
        .map(|rewound| rewound.removed.len());
    drop(sqlite);
    result
}

#[cfg(test)]
mod tests;
