//! Inbound message router: the messaging half of upstream `GatewayRunner`
//! (`gateway/run_inbound.py`, `run_busy.py`, `slash_commands_session.py`).
//!
//! Each platform's listener hands [`MessageEvent`]s to [`GatewayRouter::handle`], which
//! 1. authorizes the sender (allowlists, pairing) and answers unknown DMs with a pairing code,
//!    a one-time decline or silence;
//! 2. maps the source to a session key and the key to a stored session (`/new` and `/reset`
//!    start a fresh one);
//! 3. runs one agent turn per session at a time: a message that arrives while the session is
//!    busy interrupts the running turn (default) or waits behind it (`busy_input_mode: queue`),
//!    with a debounced acknowledgement;
//! 4. sends the reply back through the platform, chunked to its message limit.
//!
//! Not ported: other slash commands, steering into a running turn, the durable admission FIFO,
//! restart drains, home-channel owner notices, approval prompts on messaging platforms,
//! reply-to/media context, and streaming edits.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use hermes_contracts::SessionId;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::authz::{AuthzNames, is_authorized_with_config, unauthorized_dm_behavior};
use crate::chunking::chunk_markdown_message_with;
use crate::pairing::{self, PairingStore};
use crate::platform::{ChatType, MessageEvent, Platform, PlatformId, SessionSource};
use crate::routes::RouteIndex;
use crate::session_key::build_session_key;
use crate::settings::{BusyMode, DmBehavior, GatewaySettings};

/// Upstream `gateway.turn_error`.
pub const TURN_ERROR_REPLY: &str = "Sorry, I encountered an error.";
pub const RESET_EXISTING_REPLY: &str = "✨ Session reset! Starting fresh.";
pub const RESET_NEW_REPLY: &str = "✨ New session started!";
/// Busy acknowledgements are sent at most this often per session.
pub const BUSY_ACK_DEBOUNCE: Duration = Duration::from_secs(30);
/// Telegram's typing indicator lasts about five seconds.
const TYPING_REFRESH: Duration = Duration::from_secs(4);

/// One agent turn the router asks for.
pub struct TurnRequest {
    pub platform: PlatformId,
    pub session_id: SessionId,
    pub text: String,
    /// Fired when a newer message interrupts this turn or the gateway shuts down.
    pub cancel: CancellationToken,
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
}

pub type SharedEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct Route {
    platform: Arc<dyn Platform>,
    authz: AuthzNames,
}

struct Busy {
    cancel: CancellationToken,
    queue: VecDeque<MessageEvent>,
    started: Instant,
    last_ack: Option<Instant>,
}

pub struct GatewayRouter {
    platforms: HashMap<PlatformId, Route>,
    settings: GatewaySettings,
    profile: Option<String>,
    pairing: Option<PairingStore>,
    routes: RouteIndex,
    runner: Arc<dyn TurnRunner>,
    env: SharedEnv,
    sessions: Mutex<HashMap<String, Busy>>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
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
    }
}

/// Upstream `unauthorized_owner_hint`, for the log.
fn owner_hint(platform: &str, source: &SessionSource, names: &AuthzNames) -> String {
    let user_id = source.user_id.as_deref().unwrap_or_default();
    let name: String = source
        .user_name
        .as_deref()
        .unwrap_or_default()
        .chars()
        .filter(|ch| !"@<>[]()`*_~#".contains(*ch) && !ch.is_control())
        .take(64)
        .collect();
    let name = name.trim();
    let who = if name.is_empty() {
        user_id.to_owned()
    } else {
        format!("{name} ({user_id})")
    };
    let allowlist = names.allowed_users_env.as_deref().map_or_else(
        || "add the ID to this platform's allowed-users list and restart the gateway".to_owned(),
        |env_var| format!("add the ID to {env_var} in the profile .env and restart the gateway"),
    );
    format!(
        "Dropped a message from unrecognized {platform} user {who}. If that is you or someone you trust, {allowlist}; or set `unauthorized_dm_behavior: pair` for {platform} in config.yaml so unknown senders receive a pairing code you can approve with `hermes pairing approve {platform} <code>`."
    )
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
        Self {
            platforms: HashMap::new(),
            settings,
            profile,
            pairing,
            routes,
            runner,
            env,
            sessions: Mutex::default(),
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
        }
    }

    /// Serve `platform`, authorizing its senders with `authz`.
    pub fn add_platform(&mut self, platform: Arc<dyn Platform>, authz: AuthzNames) {
        self.platforms
            .insert(platform.id(), Route { platform, authz });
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
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                event = receiver.recv() => match event {
                    Some(event) => self.handle(event).await,
                    None => break,
                },
            }
        }
        self.shutdown.cancel();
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
        Ok(())
    }

    /// Admit one inbound message. Turns run on spawned tasks; this returns once the message
    /// is queued, answered (pairing, `/new`, busy ack) or dropped.
    pub async fn handle(self: &Arc<Self>, event: MessageEvent) {
        let Some(route) = self.platforms.get(&event.source.platform) else {
            eprintln!(
                "[gateway] dropping a message for unserved platform {}",
                event.source.platform
            );
            return;
        };
        let platform = route.platform.clone();
        let env = self.env.clone();
        if !is_authorized_with_config(
            &event.source,
            &route.authz,
            self.pairing.as_ref(),
            &|name| env(name),
            self.settings.platform(event.source.platform.as_str()),
        ) {
            self.unauthorized(&platform, &route.authz, &event.source)
                .await;
            return;
        }
        if event.text.trim().is_empty() && event.media.is_empty() {
            return;
        }
        let key = self.session_key(&event.source);
        if let Some((command, _)) = parse_command(&event.text)
            && self
                .settings
                .reset_triggers
                .iter()
                .any(|trigger| trigger.eq_ignore_ascii_case(&command))
        {
            self.reset(&key, &platform, &event).await;
            return;
        }
        let ack = {
            let mut sessions = self.lock_sessions();
            if let Some(busy) = sessions.get_mut(&key) {
                busy.queue.push_back(event.clone());
                if self.settings.busy_input_mode == BusyMode::Interrupt {
                    busy.cancel.cancel();
                }
                let now = Instant::now();
                let due = busy
                    .last_ack
                    .is_none_or(|last| now.duration_since(last) >= BUSY_ACK_DEBOUNCE);
                if due {
                    busy.last_ack = Some(now);
                }
                Some(due.then(|| {
                    busy_ack(
                        self.settings.busy_input_mode,
                        now.duration_since(busy.started),
                    )
                }))
            } else {
                sessions.insert(
                    key.clone(),
                    Busy {
                        cancel: CancellationToken::new(),
                        queue: VecDeque::new(),
                        started: Instant::now(),
                        last_ack: None,
                    },
                );
                None
            }
        };
        match ack {
            Some(Some(text)) => {
                let thread = event.source.thread_id.clone();
                self.send(
                    &platform,
                    &event.source.chat_id,
                    &text,
                    None,
                    thread.as_deref(),
                )
                .await;
            }
            Some(None) => {}
            None => {
                let router = self.clone();
                self.tasks.spawn(async move {
                    router.drive(key, platform, event).await;
                });
            }
        }
    }

    /// Run the session's turns one after another until its queue is empty.
    async fn drive(self: Arc<Self>, key: String, platform: Arc<dyn Platform>, first: MessageEvent) {
        let mut next = Some(first);
        while let Some(event) = next {
            let cancel = {
                let mut sessions = self.lock_sessions();
                let Some(busy) = sessions.get_mut(&key) else {
                    return;
                };
                busy.cancel = self.shutdown.child_token();
                busy.started = Instant::now();
                busy.cancel.clone()
            };
            self.run_turn(&key, &platform, &event, cancel).await;
            next = {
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
        }
    }

    async fn run_turn(
        &self,
        key: &str,
        platform: &Arc<dyn Platform>,
        event: &MessageEvent,
        cancel: CancellationToken,
    ) {
        let source = &event.source;
        let thread = source.thread_id.as_deref();
        let session_id = match self.routes.get_or_create(key) {
            Ok(id) => id,
            Err(error) => {
                eprintln!("[gateway] could not record the session route for {key}: {error}");
                self.send(platform, &source.chat_id, TURN_ERROR_REPLY, None, thread)
                    .await;
                return;
            }
        };
        let request = TurnRequest {
            platform: source.platform.clone(),
            session_id,
            text: event.text.clone(),
            cancel: cancel.clone(),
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
            }
            Err(_) if cancel.is_cancelled() => {
                success = false;
            }
            Err(error) => {
                success = false;
                eprintln!("[gateway] turn failed for {key}: {error:#}");
                self.send(platform, &source.chat_id, TURN_ERROR_REPLY, None, thread)
                    .await;
            }
        }
        platform.on_processing_complete(event, success).await;
    }

    async fn reset(&self, key: &str, platform: &Arc<dyn Platform>, event: &MessageEvent) {
        if let Some(busy) = self.lock_sessions().get_mut(key) {
            busy.queue.clear();
            busy.cancel.cancel();
        }
        let thread = event.source.thread_id.as_deref();
        let text = match self.routes.reset(key) {
            Ok((_, Some(_))) => RESET_EXISTING_REPLY,
            Ok((_, None)) => RESET_NEW_REPLY,
            Err(error) => {
                eprintln!("[gateway] could not reset the session for {key}: {error}");
                TURN_ERROR_REPLY
            }
        };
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
                eprintln!(
                    "[gateway] Unauthorized user (ignored): {}",
                    owner_hint(&platform_name, source, names)
                );
            }
        }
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
    async fn send(
        &self,
        platform: &Arc<dyn Platform>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
        thread_id: Option<&str>,
    ) {
        let capabilities = platform.capabilities();
        let unit = capabilities.length_unit;
        let chunks = match capabilities.max_message_length {
            Some(limit) => chunk_markdown_message_with(text, limit, |part| unit.measure(part)),
            None => vec![text.to_owned()],
        };
        let metadata = thread_id.map(|thread| json!({"thread_id": thread}));
        for (index, chunk) in chunks.iter().enumerate() {
            let reply_to = if index == 0 { reply_to } else { None };
            let result = platform
                .send(chat_id, chunk, reply_to, metadata.as_ref())
                .await;
            if !result.success {
                eprintln!(
                    "[gateway] {} send failed: {}",
                    platform.id(),
                    result.error.as_deref().unwrap_or("unknown error")
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
