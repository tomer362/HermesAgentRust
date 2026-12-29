//! A2A (Agent-to-Agent) inbound adapter, ported from upstream `plugins/platforms/a2a/adapter.py`.
//!
//! Serves an A2A v1.0 Agent Card (`/.well-known/agent-card.json` + legacy `agent.json`), `/health`
//! and `/metrics` plus JSON-RPC over HTTP: `message/send`, `message/stream` (SSE),
//! `tasks/get`, `tasks/list`, `tasks/cancel`, `tasks/subscribe` and task push-notification
//! config CRUD, accepting both v1.0 PascalCase and legacy slash aliases. Security is on by
//! default: no token binds loopback-only, constant-time peer-token/shared-bearer auth,
//! trusted-peer gating, browser-POST refusal in localhost mode, prompt-injection framing,
//! outbound credential redaction, per-identity rate limiting, anti-loop turn caps, HMAC-signed
//! push callbacks and FIFO per-context task replies wired to `send()`. Multi-profile forwarded
//! agents, outbound client tools, conversation JSONL persistence and the orphan watchdog thread
//! remain documented gaps (inbound root agent only, on-demand orphan sweep).

pub mod protocol;
pub mod security;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendResult, SessionSource,
};
use crate::platform_support::{extra_bool, extra_text, parse_csv};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_PORT: u16 = 9900;
pub const DEFAULT_REPLY_TIMEOUT: f64 = 300.0;
pub const MIN_ORPHAN_TIMEOUT: f64 = 300.0;
pub const MAX_ORPHAN_TIMEOUT: f64 = 86_400.0;
pub const MAX_BODY: usize = 1_048_576;
pub const DEFAULT_DESCRIPTION: &str = "Hermes Agent — a general-purpose agent reachable over A2A.";
const MAX_FORWARDED_INPUTS: usize = 1000;

#[derive(Debug, Clone)]
pub struct A2AConfig {
    pub bearer_token: String,
    pub raw_peer_tokens: String,
    pub trusted_peers: Vec<String>,
    pub allow_all_users: bool,
    pub requested_host: String,
    pub port: u16,
    pub agent_name: String,
    pub description: String,
    pub advertised_toolsets: Vec<String>,
    pub public_url: String,
    pub push_secret: String,
    pub reply_timeout: f64,
    pub max_pingpong_turns: usize,
    pub rate_limit: usize,
    pub allow_private_callback_urls: bool,
}

impl Default for A2AConfig {
    fn default() -> Self {
        Self {
            bearer_token: String::new(),
            raw_peer_tokens: String::new(),
            trusted_peers: Vec::new(),
            allow_all_users: false,
            requested_host: "127.0.0.1".to_owned(),
            port: DEFAULT_PORT,
            agent_name: "hermes-agent".to_owned(),
            description: DEFAULT_DESCRIPTION.to_owned(),
            advertised_toolsets: Vec::new(),
            public_url: String::new(),
            push_secret: String::new(),
            reply_timeout: DEFAULT_REPLY_TIMEOUT,
            max_pingpong_turns: protocol::DEFAULT_MAX_PINGPONG,
            rate_limit: protocol::RATE_LIMIT_DEFAULT,
            allow_private_callback_urls: false,
        }
    }
}

impl A2AConfig {
    pub fn from_extra(
        extra: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let env_or = |extra_key: &str, env_name: &str| {
            extra_text(extra, extra_key, env_name, env).unwrap_or_default()
        };
        let requested_host = extra
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env("A2A_HOST")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| defaults.requested_host.clone());
        let agent_name =
            extra_text(extra, "agent_name", "A2A_AGENT_NAME", env).unwrap_or_else(|| {
                env("HOSTNAME")
                    .map(|host| format!("hermes-{}", host.trim()))
                    .filter(|name| name != "hermes-")
                    .unwrap_or_else(|| defaults.agent_name.clone())
            });
        let advertised_toolsets = if let Some(value) = extra.get("advertised_toolsets") {
            crate::platform_support::parse_list(Some(value))
        } else {
            env("A2A_ADVERTISED_TOOLSETS")
                .map(|raw| parse_csv(&raw))
                .unwrap_or_default()
        };
        let peer_tokens = extra
            .get("peer_tokens")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| env("A2A_PEER_TOKENS"))
            .unwrap_or_default();
        let trusted_peers = if let Some(value) = extra.get("trusted_peers") {
            crate::platform_support::parse_list(Some(value))
        } else {
            env("A2A_TRUSTED_PEERS")
                .map(|raw| parse_csv(&raw))
                .unwrap_or_default()
        };
        let allow_all_users =
            extra_bool(extra, "allow_all_users", "A2A_ALLOW_ALL_USERS", false, env);
        let rate_limit = extra_text(extra, "rate_limit", "A2A_RATE_LIMIT", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.rate_limit)
            .max(1);
        let reply_timeout = extra_text(extra, "reply_timeout", "A2A_REPLY_TIMEOUT", env)
            .and_then(|raw| raw.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(|value| value.max(1.0))
            .unwrap_or(defaults.reply_timeout);
        let max_turns = extra
            .get("max_pingpong_turns")
            .and_then(|value| value.as_u64().map(|n| n as usize))
            .or_else(|| env("A2A_MAX_PINGPONG_TURNS").and_then(|raw| raw.trim().parse().ok()))
            .unwrap_or(defaults.max_pingpong_turns)
            .clamp(1, protocol::HARD_MAX_PINGPONG);
        Self {
            bearer_token: env_or("bearer_token", "A2A_BEARER_TOKEN"),
            raw_peer_tokens: peer_tokens,
            trusted_peers,
            allow_all_users,
            requested_host,
            port: extra_text(extra, "port", "A2A_PORT", env)
                .and_then(|raw| raw.trim().parse::<u16>().ok())
                .unwrap_or(defaults.port),
            agent_name,
            description: extra_text(extra, "agent_description", "A2A_AGENT_DESCRIPTION", env)
                .unwrap_or_else(|| defaults.description.clone()),
            advertised_toolsets,
            public_url: env_or("public_url", "A2A_PUBLIC_URL"),
            push_secret: env_or("push_secret", "A2A_PUSH_SECRET"),
            reply_timeout,
            max_pingpong_turns: max_turns,
            rate_limit,
            allow_private_callback_urls: extra_bool(
                extra,
                "allow_private_callback_urls",
                "A2A_ALLOW_PRIVATE_CALLBACK_URLS",
                false,
                env,
            ),
        }
    }

    pub fn reply_timeout(&self) -> f64 {
        self.reply_timeout.max(1.0)
    }

    pub fn orphan_timeout(&self) -> f64 {
        self.reply_timeout()
            .clamp(MIN_ORPHAN_TIMEOUT, MAX_ORPHAN_TIMEOUT)
    }
}

struct PendingState {
    by_task: HashMap<String, (String, oneshot::Sender<(String, String)>)>,
    by_context: HashMap<String, VecDeque<String>>,
    active: HashSet<String>,
    forwarded_inputs: VecDeque<(String, String)>,
}

impl PendingState {
    fn new() -> Self {
        Self {
            by_task: HashMap::new(),
            by_context: HashMap::new(),
            active: HashSet::new(),
            forwarded_inputs: VecDeque::new(),
        }
    }
}

struct A2AInner {
    config: A2AConfig,
    security: security::A2ASecurityContext,
    bind_host: String,
    tasks: protocol::TaskStore,
    turns: protocol::TurnTracker,
    rate: protocol::RateLimiter,
    metrics: Mutex<protocol::Metrics>,
    pending: Mutex<PendingState>,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    client: reqwest::Client,
    connected: AtomicBool,
}

pub struct A2APlatform {
    inner: Arc<A2AInner>,
}

impl A2APlatform {
    pub fn new(config: A2AConfig) -> Result<Self> {
        let security = security::A2ASecurityContext::new(
            &config.bearer_token,
            &config.raw_peer_tokens,
            &config.trusted_peers,
            config.allow_all_users,
            &config.requested_host,
            &config.push_secret,
        );
        let bind_host = security.resolve_bind_host();
        let rate = protocol::RateLimiter::new(config.rate_limit);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("build the A2A callback client")?;
        let metrics = protocol::Metrics {
            started: Some(Instant::now()),
            ..protocol::Metrics::default()
        };
        Ok(Self {
            inner: Arc::new(A2AInner {
                config,
                security,
                bind_host,
                tasks: protocol::TaskStore::default(),
                turns: protocol::TurnTracker::default(),
                rate,
                metrics: Mutex::new(metrics),
                pending: Mutex::new(PendingState::new()),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                bound_addr: Mutex::default(),
                client,
                connected: AtomicBool::new(false),
            }),
        })
    }

    pub fn config(&self) -> &A2AConfig {
        &self.inner.config
    }

    pub fn security(&self) -> &security::A2ASecurityContext {
        &self.inner.security
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn bound_port(&self) -> Option<u16> {
        self.inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|addr| addr.port())
    }

    pub fn tasks(&self) -> &protocol::TaskStore {
        &self.inner.tasks
    }

    pub fn metrics_snapshot(&self) -> Value {
        self.inner
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    pub fn fail_orphans_once(&self) -> Vec<String> {
        let active: Vec<String> = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .iter()
            .cloned()
            .collect();
        let failed = self
            .inner
            .tasks
            .fail_orphans(self.inner.config.orphan_timeout(), &active);
        if !failed.is_empty() {
            self.inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tasks_failed += failed.len() as u64;
        }
        failed
    }

    fn base_url(&self, forwarded: Option<&str>) -> String {
        if !self.inner.config.public_url.is_empty() {
            return self
                .inner
                .config
                .public_url
                .trim_end_matches('/')
                .to_owned();
        }
        if let Some(forwarded) = forwarded
            && !forwarded.is_empty()
        {
            return forwarded.trim_end_matches('/').to_owned();
        }
        let port = self.bound_port().unwrap_or(self.inner.config.port);
        if self.inner.bind_host.contains(':') {
            format!("http://[{}]:{port}/", self.inner.bind_host)
        } else {
            format!("http://{}:{port}/", self.inner.bind_host)
        }
    }

    fn card(&self, forwarded: Option<&str>) -> Value {
        let url = self.base_url(forwarded);
        let skills = protocol::skills_from_toolsets(&self.inner.config.advertised_toolsets);
        protocol::build_agent_card(
            &self.inner.config.agent_name,
            &url,
            &self.inner.config.description,
            &skills,
            true,
            true,
            !self.inner.security.localhost_only(),
            "",
        )
    }

    fn forwarded_url(&self, headers: &HeaderMap) -> Option<String> {
        let host = headers
            .get("x-forwarded-host")
            .or_else(|| headers.get("host"))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())?;
        let scheme = headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("http");
        Some(format!("{scheme}://{host}/"))
    }

    fn note_forwarded_input(&self, input_id: &str) -> Option<String> {
        let pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, task_id)) = pending
            .forwarded_inputs
            .iter()
            .find(|(existing, _)| existing == input_id)
        {
            return Some(task_id.clone());
        }
        None
    }

    fn remember_forwarded_input(&self, input_id: &str, task_id: &str) {
        let mut pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .forwarded_inputs
            .push_back((input_id.to_owned(), task_id.to_owned()));
        while pending.forwarded_inputs.len() > MAX_FORWARDED_INPUTS {
            pending.forwarded_inputs.pop_front();
        }
    }

    fn forget_forwarded_input(&self, input_id: &str) {
        let mut pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.forwarded_inputs.retain(|(id, _)| id != input_id);
    }

    fn register_inline_push(&self, task_id: &str, params: &Value) {
        let Some(config) = params
            .get("configuration")
            .and_then(|value| value.get("taskPushNotificationConfig"))
        else {
            return;
        };
        let url = config
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| {
                config
                    .get("pushNotificationConfig")
                    .and_then(|inner| inner.get("url"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        if !url.is_empty() {
            self.inner.tasks.set_push_config(task_id, url, "", "");
        }
    }

    async fn push_notification(&self, task_id: &str, context_id: &str, state: &str, reply: &str) {
        let url = self.inner.tasks.pop_push_url(task_id);
        if url.is_empty() {
            return;
        }
        if !security::is_safe_callback_url(
            &url,
            self.inner.security.localhost_only(),
            self.inner.config.allow_private_callback_urls,
        ) {
            self.inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_failed += 1;
            return;
        }
        let text: String = reply.chars().take(2000).collect();
        let payload = protocol::status_update(task_id, context_id, state, &text);
        let signature = self.inner.security.sign_push_payload(&payload);
        let mut request = self
            .inner
            .client
            .post(&url)
            .json(&payload)
            .timeout(Duration::from_secs(10));
        if !signature.is_empty() {
            request = request.header("X-A2A-Signature", signature);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                self.inner
                    .metrics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push_sent += 1;
            }
            Ok(_) | Err(_) => {
                self.inner
                    .metrics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push_failed += 1;
            }
        }
    }

    fn resolve_oldest_for_context(&self, context_id: &str, state: &str, reply: &str) -> bool {
        let mut pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut waiter_found = None;
        loop {
            let next_task = pending
                .by_context
                .get_mut(context_id)
                .and_then(|queue| queue.pop_front());
            let Some(task_id) = next_task else {
                pending.by_context.remove(context_id);
                break;
            };
            if let Some((_, waiter)) = pending.by_task.remove(&task_id) {
                pending.active.remove(&task_id);
                waiter_found = Some(waiter);
                if pending
                    .by_context
                    .get(context_id)
                    .is_some_and(|queue| queue.is_empty())
                {
                    pending.by_context.remove(context_id);
                }
                break;
            }
        }
        if let Some(waiter) = waiter_found {
            let _ = waiter.send((state.to_owned(), reply.to_owned()));
            true
        } else {
            false
        }
    }

    fn resolve_task(&self, task_id: &str, state: &str, reply: &str) -> bool {
        let mut pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((context_id, waiter)) = pending.by_task.remove(task_id) {
            pending.active.remove(task_id);
            if let Some(queue) = pending.by_context.get_mut(&context_id) {
                queue.retain(|id| id != task_id);
                if queue.is_empty() {
                    pending.by_context.remove(&context_id);
                }
            }
            let _ = waiter.send((state.to_owned(), reply.to_owned()));
            return true;
        }
        false
    }

    fn end_task(&self, record: &protocol::TaskRecord, state: &str, text: &str) -> Value {
        self.inner.tasks.complete(&record.task_id, state, text);
        if state == protocol::STATE_FAILED || state == protocol::STATE_REJECTED {
            self.inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tasks_failed += 1;
        }
        protocol::build_task(&record.task_id, &record.context_id, state, text)
    }

    fn finalize_task(
        &self,
        task_id: &str,
        context_id: &str,
        peer: &str,
        state: String,
        raw_reply: String,
    ) -> (String, String) {
        let mut reply = security::redact_outbound(&raw_reply);
        let mut state = state;
        let stripped = reply.trim_start().to_owned();
        if state == protocol::STATE_COMPLETED
            && stripped
                .to_ascii_uppercase()
                .starts_with(protocol::INPUT_REQUIRED_MARKER)
        {
            state = protocol::STATE_INPUT_REQUIRED.to_owned();
            reply = stripped[protocol::INPUT_REQUIRED_MARKER.len()..]
                .trim()
                .to_owned();
        }
        self.inner.tasks.complete(task_id, &state, &reply);
        {
            let mut metrics = self
                .inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(
                state.as_str(),
                protocol::STATE_COMPLETED | protocol::STATE_INPUT_REQUIRED
            ) {
                metrics.outbound_total += 1;
                metrics.tasks_completed += 1;
            } else {
                metrics.tasks_failed += 1;
            }
        }
        self.resolve_task(task_id, &state, &reply);
        let inner = self.inner.clone();
        let task_id_owned = task_id.to_owned();
        let context_owned = context_id.to_owned();
        let state_owned = state.clone();
        let reply_owned = reply.clone();
        tokio::spawn(async move {
            let platform = A2APlatform { inner };
            platform
                .push_notification(&task_id_owned, &context_owned, &state_owned, &reply_owned)
                .await;
        });
        let _ = peer;
        (state, reply)
    }

    /// Validate, register and dispatch one inbound task. Returns either a terminal task or a
    /// pending task waiter the HTTP/SSE layer awaits.
    async fn prepare_task(
        &self,
        params: &Value,
        peer: &str,
    ) -> std::result::Result<PreparedTask, String> {
        let text = protocol::extract_text(params);
        let message_id = protocol::extract_message_id(params);
        let mut context_id = protocol::extract_context_id(params);
        if context_id.is_empty() {
            context_id = if !message_id.is_empty() {
                protocol::message_context_id(&format!("\0{peer}"), &message_id)
            } else {
                protocol::new_context_id()
            };
        }
        let input_id = (!message_id.is_empty()).then(|| {
            format!(
                "a2a-msg:{}",
                hex_sha256(&format!("{context_id}\0{message_id}"))
            )
        });
        if let Some(input_id) = &input_id
            && let Some(existing_task) = self.note_forwarded_input(input_id)
            && let Some(record) = self.inner.tasks.get(&existing_task, "", "")
        {
            return Ok(PreparedTask::Terminal(protocol::TaskStore::to_task(
                &record, true,
            )));
        }
        let task_id = protocol::new_task_id();
        let turn = self.inner.turns.track(&context_id);
        let record = self.inner.tasks.create(
            &task_id,
            &context_id,
            peer,
            "",
            "",
            input_id.as_deref().unwrap_or(&task_id),
        );
        if turn > self.inner.config.max_pingpong_turns {
            self.inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .anti_loop_triggers += 1;
            if let Some(input_id) = &input_id {
                self.forget_forwarded_input(input_id);
            }
            return Ok(PreparedTask::Terminal(self.end_task(
                &record,
                protocol::STATE_REJECTED,
                &format!(
                    "Anti-loop protection: context {context_id} exceeded {} turns. Start a new context or increase A2A_MAX_PINGPONG_TURNS.",
                    self.inner.config.max_pingpong_turns
                ),
            )));
        }
        if text.is_empty() {
            if let Some(input_id) = &input_id {
                self.forget_forwarded_input(input_id);
            }
            return Ok(PreparedTask::Terminal(self.end_task(
                &record,
                protocol::STATE_REJECTED,
                "Empty task — nothing to do.",
            )));
        }
        let framed = security::wrap_inbound(peer, &text);
        if let Some(input_id) = &input_id {
            self.remember_forwarded_input(input_id, &task_id);
        }
        self.register_inline_push(&task_id, params);
        {
            let mut metrics = self
                .inner
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            metrics.inbound_total += 1;
        }
        let sender = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sender) = sender else {
            return Ok(PreparedTask::Terminal(self.end_task(
                &record,
                protocol::STATE_FAILED,
                "Agent gateway not ready to accept A2A tasks.",
            )));
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.active.insert(task_id.clone());
            pending
                .by_task
                .insert(task_id.clone(), (context_id.clone(), tx));
            pending
                .by_context
                .entry(context_id.clone())
                .or_default()
                .push_back(task_id.clone());
        }
        let mut source = SessionSource::new(PlatformId::new("a2a"), context_id.clone());
        source.chat_name = Some(format!("a2a:{peer}"));
        source.chat_type = ChatType::Dm;
        source.user_id = Some(peer.to_owned());
        source.user_name = Some(peer.to_owned());
        source.message_id = Some(task_id.clone());
        let mut event = MessageEvent::text(source, framed);
        event.message_type = MessageType::Text;
        event.message_id = Some(task_id.clone());
        if sender.send(event).await.is_err() {
            return Ok(PreparedTask::Terminal(self.end_task(
                &record,
                protocol::STATE_FAILED,
                "Agent gateway not ready to accept A2A tasks.",
            )));
        }
        self.inner
            .tasks
            .set_state(&task_id, protocol::STATE_WORKING);
        Ok(PreparedTask::Pending(PendingTask {
            task_id,
            context_id,
            peer: peer.to_owned(),
            receiver: rx,
            timeout: Duration::from_secs_f64(self.inner.config.reply_timeout()),
        }))
    }

    async fn complete_pending(&self, pending: PendingTask) -> Value {
        let PendingTask {
            task_id,
            context_id,
            peer,
            receiver,
            timeout,
        } = pending;
        let (state, reply) = match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(_)) => (
                protocol::STATE_FAILED.to_owned(),
                "[agent did not reply in time]".to_owned(),
            ),
            Err(_) => {
                self.resolve_task(&task_id, protocol::STATE_FAILED, "");
                (
                    protocol::STATE_FAILED.to_owned(),
                    "[agent did not reply in time]".to_owned(),
                )
            }
        };
        let (state, reply) = self.finalize_task(&task_id, &context_id, &peer, state, reply);
        let record =
            self.inner
                .tasks
                .get(&task_id, "", "")
                .unwrap_or_else(|| protocol::TaskRecord {
                    task_id: task_id.clone(),
                    context_id: context_id.clone(),
                    peer: peer.clone(),
                    agent_slug: String::new(),
                    tenant: String::new(),
                    input_id: String::new(),
                    state: state.clone(),
                    reply: reply.clone(),
                    created_at: Instant::now(),
                    created_iso: protocol::now_iso(),
                    push_url: String::new(),
                    push_config_id: String::new(),
                });
        let _ = (task_id, context_id, peer, state, reply);
        protocol::TaskStore::to_task(&record, true)
    }
}

struct PendingTask {
    task_id: String,
    context_id: String,
    peer: String,
    receiver: oneshot::Receiver<(String, String)>,
    timeout: Duration,
}

enum PreparedTask {
    Terminal(Value),
    Pending(PendingTask),
}

fn hex_sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn scope_for_method(method: &str) -> Option<(&'static str, bool)> {
    match method {
        "SendMessage" => Some(("send", true)),
        "message/send" => Some(("send", false)),
        "SendStreamingMessage" => Some(("stream", true)),
        "message/stream" => Some(("stream", false)),
        "GetTask" => Some(("get", true)),
        "tasks/get" => Some(("get", false)),
        "ListTasks" => Some(("list", true)),
        "tasks/list" => Some(("list", false)),
        "CancelTask" => Some(("cancel", true)),
        "tasks/cancel" => Some(("cancel", false)),
        "SubscribeToTask" => Some(("subscribe", true)),
        "tasks/subscribe" => Some(("subscribe", false)),
        "CreateTaskPushNotificationConfig" => Some(("push_create", true)),
        "tasks/pushNotificationConfig/create"
        | "tasks/pushNotificationConfig/set"
        | "tasks/pushNotification/set" => Some(("push_create", false)),
        "GetTaskPushNotificationConfig" => Some(("push_get", true)),
        "tasks/pushNotificationConfig/get" => Some(("push_get", false)),
        "ListTaskPushNotificationConfigs" => Some(("push_list", true)),
        "tasks/pushNotificationConfig/list" => Some(("push_list", false)),
        "DeleteTaskPushNotificationConfig" => Some(("push_delete", true)),
        "tasks/pushNotificationConfig/delete" => Some(("push_delete", false)),
        _ => None,
    }
}

fn rpc_error_response(status: StatusCode, req_id: &Value, code: i64, message: &str) -> Response {
    let mut response = (
        status,
        axum::Json(protocol::jsonrpc_error(req_id, code, message)),
    )
        .into_response();
    response
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    response
}

fn json_response(payload: Value) -> Response {
    axum::Json(payload).into_response()
}

/// Validate and execute one JSON-RPC request object (methods other than SSE streaming).
async fn handle_rpc(
    inner: Arc<A2AInner>,
    identity: String,
    req_id: Value,
    method: &str,
    params: &Value,
    is_v1: bool,
) -> Result<Value, (i64, String)> {
    let platform = A2APlatform { inner };
    if !params.is_object() {
        return Err((
            protocol::ERR_INVALID_PARAMS,
            "params must be an object".to_owned(),
        ));
    }
    if !platform.inner.rate.allow(&identity) {
        platform
            .inner
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rate_limit_triggers += 1;
        return Err((protocol::ERR_RATE_LIMITED, "rate limit exceeded".to_owned()));
    }
    if !platform.inner.security.is_trusted_peer(&identity) {
        return Err((
            protocol::ERR_UNTRUSTED_PEER,
            format!("peer '{identity}' not trusted"),
        ));
    }
    let (handler, _) = scope_for_method(method).ok_or_else(|| {
        (
            protocol::ERR_METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
    })?;
    match handler {
        "send" => {
            let prepared = platform
                .prepare_task(params, &identity)
                .await
                .map_err(|error| (protocol::ERR_PARSE, error))?;
            let task = match prepared {
                PreparedTask::Terminal(task) => task,
                PreparedTask::Pending(pending) => platform.complete_pending(pending).await,
            };
            let payload = if is_v1 {
                protocol::send_message_response(&task)
            } else {
                task
            };
            Ok(protocol::jsonrpc_result(&req_id, payload))
        }
        "get" => {
            let task_id = params
                .get("taskId")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match platform.inner.tasks.get(task_id, "", "") {
                Some(record) => Ok(protocol::jsonrpc_result(
                    &req_id,
                    protocol::TaskStore::to_task(&record, true),
                )),
                None => Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("task not found: {task_id}"),
                )),
            }
        }
        "list" => {
            let offset = params
                .get("pageToken")
                .and_then(|value| {
                    value
                        .as_u64()
                        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
                })
                .unwrap_or(0) as usize;
            let page_size = params
                .get("pageSize")
                .and_then(|value| value.as_u64().map(|n| n as usize))
                .unwrap_or(50)
                .clamp(1, 100);
            let context_id = params
                .get("contextId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = params
                .get("status")
                .or_else(|| params.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let include_artifacts = params
                .get("includeArtifacts")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (records, next, total) = platform
                .inner
                .tasks
                .list(context_id, state, page_size, offset, "", "");
            let tasks: Vec<Value> = records
                .iter()
                .map(|record| protocol::TaskStore::to_task(record, include_artifacts))
                .collect();
            Ok(protocol::jsonrpc_result(
                &req_id,
                json!({
                    "tasks": tasks,
                    "nextPageToken": if next == 0 { String::new() } else { next.to_string() },
                    "pageSize": page_size,
                    "totalSize": total,
                }),
            ))
        }
        "cancel" => {
            let task_id = params
                .get("taskId")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(record) = platform.inner.tasks.get(task_id, "", "") else {
                return Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("task not found: {task_id}"),
                ));
            };
            if protocol::is_terminal(&record.state) {
                return Err((
                    protocol::ERR_TASK_NOT_CANCELABLE,
                    format!("task {task_id} already {}", record.state),
                ));
            }
            platform
                .inner
                .tasks
                .complete(task_id, protocol::STATE_CANCELED, "");
            platform.inner.turns.reset(&record.context_id);
            platform.resolve_task(task_id, protocol::STATE_CANCELED, "");
            let updated = platform.inner.tasks.get(task_id, "", "").unwrap_or(record);
            Ok(protocol::jsonrpc_result(
                &req_id,
                protocol::TaskStore::to_task(&updated, true),
            ))
        }
        "push_create" => {
            let task_id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
            let url = params
                .get("pushNotificationConfig")
                .or_else(|| params.get("config"))
                .and_then(|config| config.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if task_id.is_empty() || url.is_empty() {
                return Err((
                    protocol::ERR_INVALID_PARAMS,
                    "taskId and pushNotificationConfig.url required".to_owned(),
                ));
            }
            match platform.inner.tasks.set_push_config(task_id, url, "", "") {
                Some(config) => Ok(protocol::jsonrpc_result(&req_id, config)),
                None => Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("task not found: {task_id}"),
                )),
            }
        }
        "push_get" => {
            let task_id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
            let config_id = params
                .get("id")
                .or_else(|| params.get("configId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if task_id.is_empty() {
                return Err((protocol::ERR_INVALID_PARAMS, "taskId required".to_owned()));
            }
            match platform
                .inner
                .tasks
                .get_push_config(task_id, config_id, "", "")
            {
                Some(config) => Ok(protocol::jsonrpc_result(&req_id, config)),
                None => Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("push config not found for task: {task_id}"),
                )),
            }
        }
        "push_list" => {
            let task_id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
            if task_id.is_empty() {
                return Err((protocol::ERR_INVALID_PARAMS, "taskId required".to_owned()));
            }
            let configs = platform.inner.tasks.list_push_configs(task_id, "", "");
            if configs.is_empty() && platform.inner.tasks.get(task_id, "", "").is_none() {
                return Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("push config not found for task: {task_id}"),
                ));
            }
            Ok(protocol::jsonrpc_result(
                &req_id,
                json!({"configs": configs, "nextPageToken": ""}),
            ))
        }
        "push_delete" => {
            let task_id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
            let config_id = params
                .get("id")
                .or_else(|| params.get("configId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if task_id.is_empty() {
                return Err((protocol::ERR_INVALID_PARAMS, "taskId required".to_owned()));
            }
            if platform
                .inner
                .tasks
                .delete_push_config(task_id, config_id, "", "")
            {
                Ok(protocol::jsonrpc_result(&req_id, json!({"deleted": true})))
            } else {
                Err((
                    protocol::ERR_TASK_NOT_FOUND,
                    format!("push config not found for task: {task_id}"),
                ))
            }
        }
        _ => Err((
            protocol::ERR_METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )),
    }
}

async fn a2a_http(
    State(inner): State<Arc<A2AInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let host_header = headers.get("host").and_then(|value| value.to_str().ok());
    let public_url = inner.config.public_url.clone();
    let localhost_only = inner.security.localhost_only();
    if localhost_only && !security::is_loopback_host_header(host_header, &public_url) {
        return rpc_error_response(
            StatusCode::FORBIDDEN,
            &Value::Null,
            protocol::ERR_UNAUTHORIZED,
            "Host must be a loopback name or the A2A_PUBLIC_URL host (no A2A token configured)",
        );
    }
    let path = uri.path();
    if method == Method::GET {
        if matches!(
            path,
            "/.well-known/agent-card.json" | "/.well-known/agent.json"
        ) {
            let forwarded = A2APlatform {
                inner: inner.clone(),
            }
            .forwarded_url(&headers);
            let card = A2APlatform {
                inner: inner.clone(),
            }
            .card(Some(&forwarded.clone().unwrap_or_default()));
            let mut card = card;
            if let Some(forwarded) = forwarded {
                let platform = A2APlatform {
                    inner: inner.clone(),
                };
                let base = platform.base_url(Some(&forwarded));
                if let Some(object) = card.as_object_mut() {
                    object.insert("url".into(), json!(base));
                }
            }
            return json_response(card);
        }
        if path == "/metrics" {
            let platform = A2APlatform {
                inner: inner.clone(),
            };
            return json_response(platform.metrics_snapshot());
        }
        if matches!(path, "/" | "/health") {
            let platform = A2APlatform {
                inner: inner.clone(),
            };
            let identity = inner.security.authenticate(
                headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok()),
                &addr.ip().to_string(),
            );
            let mut payload = json!({"status": "ok", "agent": inner.config.agent_name});
            if localhost_only || identity.is_some() {
                let forwarded = platform.forwarded_url(&headers);
                let url = platform.base_url(forwarded.as_deref());
                payload["served_agents"] = json!([{
                    "slug": "default",
                    "name": inner.config.agent_name,
                    "url": url,
                    "tenant": null,
                    "profile": "default",
                    "local": true,
                }]);
            }
            return json_response(payload);
        }
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": "not found"})),
        )
            .into_response();
    }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
    }
    let client_ip = addr.ip().to_string();
    let identity = inner.security.authenticate(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        &client_ip,
    );
    let Some(identity) = identity else {
        return rpc_error_response(
            StatusCode::UNAUTHORIZED,
            &Value::Null,
            protocol::ERR_UNAUTHORIZED,
            "unauthorized",
        );
    };
    if localhost_only {
        let refusal = security::browser_post_refusal(
            headers.get("origin").and_then(|value| value.to_str().ok()),
            headers
                .get("sec-fetch-site")
                .and_then(|value| value.to_str().ok()),
            headers
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
        );
        if let Some(refusal) = refusal {
            return rpc_error_response(
                StatusCode::FORBIDDEN,
                &Value::Null,
                protocol::ERR_UNAUTHORIZED,
                &refusal,
            );
        }
    }
    if body.len() > MAX_BODY {
        return rpc_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &Value::Null,
            protocol::ERR_PARSE,
            "payload too large",
        );
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return rpc_error_response(
                StatusCode::BAD_REQUEST,
                &Value::Null,
                protocol::ERR_PARSE,
                "parse error",
            );
        }
    };
    let Some(object) = request.as_object() else {
        return rpc_error_response(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            protocol::ERR_INVALID_PARAMS,
            "JSON-RPC request must be an object",
        );
    };
    let req_id = object.get("id").cloned().unwrap_or(Value::Null);
    let method_name = object.get("method").and_then(Value::as_str).unwrap_or("");
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let version = headers
        .get("a2a-version")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim();
    if !version.is_empty() && version != "1.0" && version != "1.0.0" {
        return rpc_error_response(
            StatusCode::OK,
            &req_id,
            protocol::ERR_INVALID_PARAMS,
            &format!("unsupported A2A-Version: {version}"),
        );
    }
    let Some((handler, is_v1)) = scope_for_method(method_name) else {
        // Rate/trust gates still apply before method-not-found reporting where authenticated.
        if !inner.rate.allow(&identity) {
            return rpc_error_response(
                StatusCode::TOO_MANY_REQUESTS,
                &req_id,
                protocol::ERR_RATE_LIMITED,
                "rate limit exceeded",
            );
        }
        if !inner.security.is_trusted_peer(&identity) {
            return rpc_error_response(
                StatusCode::FORBIDDEN,
                &req_id,
                protocol::ERR_UNTRUSTED_PEER,
                &format!("peer '{identity}' not trusted"),
            );
        }
        return rpc_error_response(
            StatusCode::OK,
            &req_id,
            protocol::ERR_METHOD_NOT_FOUND,
            &format!("method not found: {method_name}"),
        );
    };
    if handler == "stream" {
        return a2a_stream(inner, identity, req_id, params, method_name).await;
    }
    if handler == "subscribe" {
        return a2a_subscribe(inner, identity, req_id, params).await;
    }
    match handle_rpc(inner, identity, req_id.clone(), method_name, &params, is_v1).await {
        Ok(response) => json_response(response),
        Err((code, message)) => {
            let status = match code {
                protocol::ERR_RATE_LIMITED => StatusCode::TOO_MANY_REQUESTS,
                protocol::ERR_UNTRUSTED_PEER => StatusCode::FORBIDDEN,
                _ => StatusCode::OK,
            };
            rpc_error_response(status, &req_id, code, &message)
        }
    }
}

fn sse_response(rx: mpsc::Receiver<String>) -> Response {
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|line| (Ok::<Bytes, std::io::Error>(Bytes::from(line)), rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn check_stream_gates(inner: &A2AInner, identity: &str, req_id: &Value) -> Option<Response> {
    if !inner.rate.allow(identity) {
        inner
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rate_limit_triggers += 1;
        return Some(rpc_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            req_id,
            protocol::ERR_RATE_LIMITED,
            "rate limit exceeded",
        ));
    }
    if !inner.security.is_trusted_peer(identity) {
        return Some(rpc_error_response(
            StatusCode::FORBIDDEN,
            req_id,
            protocol::ERR_UNTRUSTED_PEER,
            &format!("peer '{identity}' not trusted"),
        ));
    }
    None
}

async fn a2a_stream(
    inner: Arc<A2AInner>,
    identity: String,
    req_id: Value,
    params: Value,
    method: &str,
) -> Response {
    if let Some(response) = check_stream_gates(&inner, &identity, &req_id) {
        return response;
    }
    if !params.is_object() {
        return rpc_error_response(
            StatusCode::OK,
            &req_id,
            protocol::ERR_INVALID_PARAMS,
            "params must be an object",
        );
    }
    inner
        .metrics
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .streams_started += 1;
    let (tx, rx) = mpsc::channel::<String>(16);
    let platform = A2APlatform { inner };
    tokio::spawn(async move {
        let prepared = match platform.prepare_task(&params, &identity).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let payload = protocol::jsonrpc_error(&req_id, protocol::ERR_PARSE, &error);
                let _ = tx.send(format!("data: {payload}\n\n")).await;
                let _ = tx.send(protocol::sse_done()).await;
                return;
            }
        };
        let _ = method;
        let terminal_task = match prepared {
            PreparedTask::Terminal(task) => task,
            PreparedTask::Pending(pending) => {
                let task_id = pending.task_id.clone();
                let context_id = pending.context_id.clone();
                let submitted =
                    protocol::build_task(&task_id, &context_id, protocol::STATE_SUBMITTED, "");
                if tx
                    .send(protocol::sse_data(
                        &protocol::stream_task(&submitted),
                        Some(&req_id),
                    ))
                    .await
                    .is_err()
                {
                    let inner = platform.inner.clone();
                    let _ = platform.finalize_task(
                        &task_id,
                        &context_id,
                        &pending.peer,
                        protocol::STATE_FAILED.to_owned(),
                        "[client disconnected]".to_owned(),
                    );
                    let _ = inner;
                    return;
                }
                let _ = tx
                    .send(protocol::sse_data(
                        &protocol::status_update(
                            &task_id,
                            &context_id,
                            protocol::STATE_WORKING,
                            "",
                        ),
                        Some(&req_id),
                    ))
                    .await;
                platform.complete_pending(pending).await
            }
        };
        let task_id = terminal_task
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let context_id = terminal_task
            .get("contextId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let state = terminal_task
            .get("status")
            .and_then(|status| status.get("state"))
            .and_then(Value::as_str)
            .unwrap_or(protocol::STATE_FAILED)
            .to_owned();
        let reply = terminal_task
            .get("status")
            .and_then(|status| status.get("message"))
            .map(protocol::extract_text)
            .unwrap_or_default();
        if state == protocol::STATE_COMPLETED && !reply.is_empty() {
            let _ = tx
                .send(protocol::sse_data(
                    &protocol::artifact_update(&task_id, &context_id, &reply),
                    Some(&req_id),
                ))
                .await;
        }
        let _ = tx
            .send(protocol::sse_data(
                &protocol::status_update(
                    &task_id,
                    &context_id,
                    &state,
                    if state == protocol::STATE_COMPLETED {
                        ""
                    } else {
                        &reply
                    },
                ),
                Some(&req_id),
            ))
            .await;
        let _ = tx.send(protocol::sse_done()).await;
    });
    sse_response(rx)
}

async fn a2a_subscribe(
    inner: Arc<A2AInner>,
    identity: String,
    req_id: Value,
    params: Value,
) -> Response {
    if let Some(response) = check_stream_gates(&inner, &identity, &req_id) {
        return response;
    }
    let task_id = params
        .get("taskId")
        .or_else(|| params.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(record) = inner.tasks.get(task_id, "", "") else {
        return rpc_error_response(
            StatusCode::OK,
            &req_id,
            protocol::ERR_TASK_NOT_FOUND,
            &format!("task not found: {task_id}"),
        );
    };
    let (tx, rx) = mpsc::channel::<String>(4);
    let req_id_clone = req_id.clone();
    tokio::spawn(async move {
        let _ = tx
            .send(protocol::sse_data(
                &protocol::status_update(
                    &record.task_id,
                    &record.context_id,
                    &record.state,
                    &record.reply,
                ),
                Some(&req_id_clone),
            ))
            .await;
        let _ = tx.send(protocol::sse_done()).await;
    });
    sse_response(rx)
}

#[async_trait]
impl Platform for A2APlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("a2a")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: false,
            supports_media: false,
            supports_draft_streaming: false,
            max_message_length: None,
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let bind = format!("{}:{}", self.inner.bind_host, self.inner.config.port);
        let listener = match TcpListener::bind(&bind).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("[a2a] could not bind {bind}: {error}");
                return Ok(false);
            }
        };
        *self
            .inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        let app = Router::new()
            .fallback(a2a_http)
            .with_state(self.inner.clone());
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        tokio::spawn(async move {
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, service)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        self.inner.connected.store(true, Ordering::SeqCst);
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
        let pending: Vec<String> = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_task
            .keys()
            .cloned()
            .collect();
        for task_id in pending {
            self.resolve_task(&task_id, protocol::STATE_FAILED, "[agent shutting down]");
            self.inner
                .tasks
                .complete(&task_id, protocol::STATE_FAILED, "[agent shutting down]");
        }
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
        metadata: Option<&Value>,
    ) -> SendResult {
        // Upstream requires metadata.notify; the Rust gateway router sends final replies with
        // no metadata, so an absent flag means final and only an explicit false is ignored.
        let is_final = metadata
            .and_then(|value| value.get("notify"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if is_final {
            let _ = self.resolve_oldest_for_context(chat_id, protocol::STATE_COMPLETED, content);
        }
        SendResult::ok(Some(format!("{}", crate::platform_support::now_millis())))
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": format!("a2a:{chat_id}"), "type": "dm"})
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        let task_id = event.message_id.as_deref().unwrap_or("");
        if task_id.is_empty() {
            return;
        }
        if success {
            self.resolve_task(task_id, protocol::STATE_COMPLETED, "");
        } else {
            let _ = self.resolve_task(task_id, protocol::STATE_FAILED, "[agent processing failed]");
        }
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "a2a",
        "A2A",
        PlatformSource::Builtin,
        &["A2A_PORT"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = A2AConfig::from_extra(&config.extra, &env);
            match A2APlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[a2a] {error:#}");
                    None
                }
            }
        },
    )
}

#[cfg(test)]
mod tests;
