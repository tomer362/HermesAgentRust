//! Matrix homeserver adapter (Client-Server API), ported from upstream
//! `plugins/platforms/matrix/adapter.py`.
//!
//! Text-first: password or access-token authentication (`whoami` / `login`), `/sync` long polling
//! with since tokens, `m.room.message` normalization (text, media, replies, threads, mentions,
//! DM vs group via `m.direct` / member count), mention gating (`require_mention` default true,
//! `free_response_rooms`, `allowed_rooms`), outbound chunking by UTF-8 bytes, edits
//! (`m.replace`), reactions (`m.annotation`) with redaction for removal, typing, authenticated
//! media upload/download cached under `<profile>/cache/...`, and processing lifecycle reactions.
//!
//! Extended with HTML/LaTeX rendering, room names, authorized invite auto-join, reaction-driven
//! approval prompts and model/choice pickers.
//!
//! Depth slice 7 adds bounded E2EE protocol seams (`matrix/e2ee.rs`): `e2ee_mode` config,
//! encryption-info state-store cache with homeserver fallback, encrypted attachment upload/decrypt
//! through an injectable `MatrixCrypto` backend, warn-once encrypted drops, cross-signing
//! recovery-key verification/bootstrap and the catch-up decrypted-backlog phase. A concrete
//! built-in Olm/Megolm crypto backend remains a host injection; E2EE off/optional/required and
//! encrypted payload shapes are enforced around the seam.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

mod catch_up;
mod e2ee;
mod html;
mod picker;
pub use e2ee::{
    CrossSigningOutcome, CryptoStateStore, E2EE_INSTALL_HINT, E2eeMode, EncryptedMediaMetadata,
    EncryptionInfoSource, MatrixCrypto, RecoveryKeyTarget, encrypted_drop_warnings,
    parse_encrypted_media_metadata, resolve_e2ee_mode, setup_cross_signing,
};
pub use html::{markdown_to_matrix_html, render_matrix_html, sanitize_matrix_html};
pub use picker::{
    ChoiceSelectedCallback, MATRIX_CHOICE_PICKER_REACTIONS, MATRIX_MODEL_PICKER_REACTIONS,
    MODEL_PICKER_EXPIRED, MODEL_PICKER_TITLE, ModelSelectedCallback, PickerSelectedFuture,
};

pub const DEFAULT_MAX_MESSAGE_LENGTH: usize = 15_000;
const MAX_MESSAGE_LENGTH_CEILING: usize = 15_000;
const DEFAULT_MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_SYNC_TIMEOUT_MS: u64 = 30_000;
const SEEN_EVENT_LIMIT: usize = 1000;

type AuthzEnv = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Authorization env names declared by upstream `matrix/gateway_env.py`.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("MATRIX_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("MATRIX_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
struct MatrixApprovalPrompt {
    room_id: String,
    message_id: String,
    request_id: String,
    offered: Vec<String>,
    requester_id: Option<String>,
}

/// Emoji controls used by Matrix reaction-driven approval prompts.
pub const APPROVAL_REACTION_CHOICES: [(&str, &str); 4] = [
    ("once", "✅"),
    ("session", "🌀"),
    ("always", "♾️"),
    ("deny", "❌"),
];

#[derive(Debug, Clone)]
pub struct MatrixConfig {
    pub homeserver: String,
    pub access_token: String,
    pub user_id: String,
    pub password: String,
    pub device_id: String,
    pub max_message_length: usize,
    pub max_media_bytes: u64,
    pub require_mention: bool,
    pub thread_require_mention: bool,
    pub auto_thread: bool,
    pub session_scope: String,
    pub process_notices: bool,
    pub reactions: bool,
    pub allowed_rooms: HashSet<String>,
    pub free_response_rooms: HashSet<String>,
    pub sync_timeout_ms: u64,
    /// Opt-in startup catch-up replay window (0 disables; clamped to 86400 seconds).
    pub catch_up_window_seconds: u64,
    /// Resolved E2EE mode (`platforms.matrix.extra.e2ee_mode`, legacy `encryption` /
    /// `MATRIX_ENCRYPTION`).
    pub e2ee_mode: E2eeMode,
}

impl Default for MatrixConfig {
    fn default() -> Self {
        Self {
            homeserver: String::new(),
            access_token: String::new(),
            user_id: String::new(),
            password: String::new(),
            device_id: String::new(),
            max_message_length: DEFAULT_MAX_MESSAGE_LENGTH,
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
            require_mention: true,
            thread_require_mention: false,
            auto_thread: true,
            session_scope: "auto".to_owned(),
            process_notices: false,
            reactions: true,
            allowed_rooms: HashSet::new(),
            free_response_rooms: HashSet::new(),
            sync_timeout_ms: DEFAULT_SYNC_TIMEOUT_MS,
            catch_up_window_seconds: 0,
            e2ee_mode: E2eeMode::Off,
        }
    }
}

fn extra_text(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match extra.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => match env(env_name) {
            Some(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => default,
            },
            None => default,
        },
    }
}

fn extra_csv(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> HashSet<String> {
    let raw = extra.get(key).map_or_else(
        || env(env_name).unwrap_or_default(),
        |value| match value {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(","),
            _ => String::new(),
        },
    );
    crate::authz::allow_set(&raw).into_iter().collect()
}

impl MatrixConfig {
    pub fn new(homeserver: impl Into<String>, access_token: impl Into<String>) -> Self {
        Self {
            homeserver: homeserver.into().trim().trim_end_matches('/').to_owned(),
            access_token: access_token.into(),
            ..Self::default()
        }
    }

    /// Parse `platforms.matrix` extra with `MATRIX_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let homeserver = extra_text(extra, "homeserver", "MATRIX_HOMESERVER", env)
            .or_else(|| env("MATRIX_HOMESERVER_URL").map(|value| value.trim().to_owned()))
            .unwrap_or_default();
        let max_message_length = extra_text(
            extra,
            "max_message_length",
            "MATRIX_MAX_MESSAGE_LENGTH",
            env,
        )
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(defaults.max_message_length, |value| {
            value.clamp(500, MAX_MESSAGE_LENGTH_CEILING)
        });
        let session_scope = extra_text(extra, "session_scope", "MATRIX_SESSION_SCOPE", env)
            .map(|scope| scope.to_ascii_lowercase())
            .filter(|scope| matches!(scope.as_str(), "auto" | "room" | "thread"))
            .unwrap_or_else(|| defaults.session_scope.clone());
        Self {
            homeserver: homeserver.trim_end_matches('/').to_owned(),
            access_token: extra_text(extra, "access_token", "MATRIX_ACCESS_TOKEN", env)
                .unwrap_or_default(),
            user_id: extra_text(extra, "user_id", "MATRIX_USER_ID", env).unwrap_or_default(),
            password: extra_text(extra, "password", "MATRIX_PASSWORD", env).unwrap_or_default(),
            device_id: extra_text(extra, "device_id", "MATRIX_DEVICE_ID", env).unwrap_or_default(),
            max_message_length,
            max_media_bytes: extra_text(extra, "max_media_bytes", "MATRIX_MAX_MEDIA_BYTES", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.max_media_bytes)
                .max(1),
            require_mention: extra_bool(
                extra,
                "require_mention",
                "MATRIX_REQUIRE_MENTION",
                defaults.require_mention,
                env,
            ),
            thread_require_mention: extra_bool(
                extra,
                "thread_require_mention",
                "MATRIX_THREAD_REQUIRE_MENTION",
                defaults.thread_require_mention,
                env,
            ),
            auto_thread: extra_bool(
                extra,
                "auto_thread",
                "MATRIX_AUTO_THREAD",
                defaults.auto_thread,
                env,
            ),
            session_scope,
            process_notices: extra_bool(
                extra,
                "process_notices",
                "MATRIX_PROCESS_NOTICES",
                defaults.process_notices,
                env,
            ),
            reactions: extra_bool(
                extra,
                "reactions",
                "MATRIX_REACTIONS",
                defaults.reactions,
                env,
            ),
            allowed_rooms: extra_csv(extra, "allowed_rooms", "MATRIX_ALLOWED_ROOMS", env),
            free_response_rooms: extra_csv(
                extra,
                "free_response_rooms",
                "MATRIX_FREE_RESPONSE_ROOMS",
                env,
            ),
            sync_timeout_ms: extra_text(extra, "sync_timeout_ms", "MATRIX_SYNC_TIMEOUT_MS", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.sync_timeout_ms),
            catch_up_window_seconds: catch_up::resolve_catch_up_window(extra),
            e2ee_mode: resolve_e2ee_mode(extra, env),
        }
    }

    pub fn authenticated(&self) -> bool {
        !self.access_token.trim().is_empty()
            || (!self.user_id.trim().is_empty() && !self.password.is_empty())
    }
}

/// Matrix Client-Server API failure.
#[derive(Debug, Clone)]
struct MatrixError {
    status: u16,
    errcode: Option<String>,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for MatrixError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.errcode {
            Some(code) => write!(
                formatter,
                "Matrix API error {code} (HTTP {}): {}",
                self.status, self.message
            ),
            None => write!(
                formatter,
                "Matrix request failed (HTTP {}): {}",
                self.status, self.message
            ),
        }
    }
}

impl std::error::Error for MatrixError {}

impl MatrixError {
    fn kind(&self) -> SendErrorKind {
        let code = self.errcode.as_deref().unwrap_or("");
        match code {
            "M_UNKNOWN_TOKEN" | "M_FORBIDDEN" | "M_MISSING_TOKEN" | "M_UNAUTHORIZED" => {
                SendErrorKind::Forbidden
            }
            "M_NOT_FOUND" => SendErrorKind::NotFound,
            "M_LIMIT_EXCEEDED" => SendErrorKind::RateLimited,
            "M_TOO_LARGE" => SendErrorKind::TooLong,
            "M_BAD_JSON" | "M_NOT_JSON" | "M_INVALID_PARAM" | "M_UNRECOGNIZED" => {
                SendErrorKind::BadFormat
            }
            _ => match self.status {
                401 | 403 => SendErrorKind::Forbidden,
                404 => SendErrorKind::NotFound,
                429 => SendErrorKind::RateLimited,
                400 => SendErrorKind::BadFormat,
                status if status >= 500 || status == 0 => SendErrorKind::Transient,
                _ => SendErrorKind::Unknown,
            },
        }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            errcode: None,
            message: message.into(),
            retry_after: None,
        }
    }

    fn is_auth_failure(&self) -> bool {
        matches!(
            self.errcode.as_deref(),
            Some("M_UNKNOWN_TOKEN" | "M_MISSING_TOKEN" | "M_UNAUTHORIZED")
        ) || self.status == 401
    }
}

struct SeenEvents {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenEvents {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return true;
        }
        if self.set.contains(event_id) {
            return false;
        }
        if self.order.len() >= SEEN_EVENT_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(event_id.to_owned());
        self.set.insert(event_id.to_owned());
        true
    }
}

pub struct MatrixPlatform {
    client: reqwest::Client,
    config: MatrixConfig,
    extra: BTreeMap<String, Value>,
    access_token: Mutex<String>,
    user_id: Mutex<Option<String>>,
    device_id: Mutex<Option<String>>,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    seen: Mutex<SeenEvents>,
    txn: AtomicU64,
    reaction_events: Mutex<HashMap<(String, String, String), String>>,
    pending_reactions: Mutex<HashMap<(String, String), String>>,
    approval_registry: Mutex<Option<std::sync::Arc<crate::approval::ApprovalRegistry>>>,
    approval_prompts: Mutex<HashMap<String, MatrixApprovalPrompt>>,
    picker_prompts: Mutex<HashMap<String, picker::MatrixPickerPrompt>>,
    picker_timeout: Duration,
    catch_up_clock: Option<std::sync::Arc<dyn Fn() -> f64 + Send + Sync>>,
    catch_up_retry_delays: Vec<Duration>,
    authz_env: Option<AuthzEnv>,
    stop: Mutex<Option<CancellationToken>>,
    crypto: Option<std::sync::Arc<dyn e2ee::MatrixCrypto>>,
    crypto_state: std::sync::Arc<e2ee::CryptoStateStore>,
    encrypted_media: Mutex<HashMap<String, Option<e2ee::EncryptedMediaMetadata>>>,
    warned_encrypted_rooms: Mutex<HashSet<String>>,
}

impl MatrixPlatform {
    pub fn new(config: MatrixConfig) -> Result<Self> {
        if config.homeserver.trim().is_empty() {
            bail!("Matrix requires a homeserver URL");
        }
        if !config.authenticated() {
            bail!("Matrix requires an access token or user_id + password");
        }
        let client = crate::proxy::client_builder("MATRIX_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Matrix HTTP client")?;
        Ok(Self {
            client,
            access_token: Mutex::new(config.access_token.trim().to_owned()),
            user_id: Mutex::new(
                (!config.user_id.trim().is_empty()).then(|| config.user_id.trim().to_owned()),
            ),
            device_id: Mutex::new(
                (!config.device_id.trim().is_empty()).then(|| config.device_id.trim().to_owned()),
            ),
            config,
            extra: BTreeMap::new(),
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            seen: Mutex::new(SeenEvents::new()),
            txn: AtomicU64::new(1),
            reaction_events: Mutex::default(),
            pending_reactions: Mutex::default(),
            approval_registry: Mutex::default(),
            approval_prompts: Mutex::default(),
            picker_prompts: Mutex::default(),
            picker_timeout: Duration::from_secs(300),
            catch_up_clock: None,
            catch_up_retry_delays: vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
            ],
            authz_env: None,
            stop: Mutex::default(),
            crypto: None,
            crypto_state: std::sync::Arc::new(e2ee::CryptoStateStore::new()),
            encrypted_media: Mutex::default(),
            warned_encrypted_rooms: Mutex::default(),
        })
    }

    /// Attach the Olm/Megolm crypto backend seam (upstream `client.crypto = olm`).
    #[must_use]
    pub fn with_crypto(mut self, crypto: std::sync::Arc<dyn e2ee::MatrixCrypto>) -> Self {
        self.crypto = Some(crypto);
        self
    }

    /// Replace the crypto state store (cached encryption info + joined rooms + fallback query).
    #[must_use]
    pub fn with_crypto_state(mut self, state: std::sync::Arc<e2ee::CryptoStateStore>) -> Self {
        self.crypto_state = state;
        self
    }

    /// Attach a homeserver encryption-info query source for the state store.
    #[must_use]
    pub fn with_encryption_source(
        mut self,
        source: std::sync::Arc<dyn e2ee::EncryptionInfoSource>,
    ) -> Self {
        self.crypto_state = std::sync::Arc::new(e2ee::CryptoStateStore::new().with_source(source));
        self
    }

    /// True when E2EE is enabled and a decryptor backend is attached.
    pub fn e2ee_active(&self) -> bool {
        self.config.e2ee_mode.enabled() && self.crypto.is_some()
    }

    /// Verify cross-signing via `MATRIX_RECOVERY_KEY` or bootstrap a recovery key through the
    /// injected crypto backend (non-fatal at connect).
    pub async fn setup_e2ee_cross_signing(&self) -> Option<e2ee::CrossSigningOutcome> {
        let crypto = self.crypto.as_ref()?;
        if !self.config.e2ee_mode.enabled() {
            return None;
        }
        let env = |name: &str| hermes_config::credentials::get(name);
        let outcome = e2ee::setup_cross_signing(crypto.as_ref(), &env).await;
        match &outcome {
            e2ee::CrossSigningOutcome::Verified => {
                eprintln!("[matrix] cross-signing verified via recovery key");
            }
            e2ee::CrossSigningOutcome::VerificationFailed(error) => {
                eprintln!("[matrix] recovery key verification failed: {error}");
            }
            e2ee::CrossSigningOutcome::BootstrapFailed(error) => {
                eprintln!("[matrix] cross-signing bootstrap failed (non-fatal): {error}");
            }
            e2ee::CrossSigningOutcome::BootstrapSkipped(e2ee::RecoveryKeyTarget::Exists) => {
                eprintln!(
                    "[matrix] cross-signing keys are missing, but automatic bootstrap is skipped because MATRIX_RECOVERY_KEY_OUTPUT_FILE already exists and will not be overwritten."
                );
            }
            e2ee::CrossSigningOutcome::BootstrapSkipped(e2ee::RecoveryKeyTarget::Unusable(
                reason,
            )) => {
                eprintln!(
                    "[matrix] cross-signing keys are missing, but automatic bootstrap is skipped because MATRIX_RECOVERY_KEY_OUTPUT_FILE is not usable: {reason}"
                );
            }
            e2ee::CrossSigningOutcome::BootstrapSkipped(e2ee::RecoveryKeyTarget::NotConfigured) => {
                eprintln!(
                    "[matrix] cross-signing keys are missing; configure MATRIX_RECOVERY_KEY or set MATRIX_RECOVERY_KEY_OUTPUT_FILE to write a new recovery key once with mode 0600."
                );
            }
            e2ee::CrossSigningOutcome::Bootstrapped(path) => {
                eprintln!(
                    "[matrix] bootstrapped cross-signing; a new recovery key was written to {} with mode 0600. Move it to your secret store and set MATRIX_RECOVERY_KEY for future restarts.",
                    path.display()
                );
            }
            _ => {}
        }
        Some(outcome)
    }

    /// Override the lazy expiry window for reaction pickers (default 300s, `ZERO` expires at once).
    #[must_use]
    pub fn with_picker_timeout(mut self, timeout: Duration) -> Self {
        self.picker_timeout = timeout;
        self
    }

    /// Inject the wall clock used for Matrix catch-up windows/checkpoints (tests).
    #[must_use]
    pub fn with_clock_secs(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.catch_up_clock = Some(std::sync::Arc::new(clock));
        self
    }

    /// Override the catch-up sync retry delays (tests use empty/zero delays).
    #[must_use]
    pub fn with_catch_up_retry_delays(mut self, delays: Vec<Duration>) -> Self {
        self.catch_up_retry_delays = delays;
        self
    }

    fn now_secs(&self) -> f64 {
        self.catch_up_clock.as_ref().map_or_else(
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0)
            },
            |clock| clock(),
        )
    }

    fn catch_up_window(&self) -> u64 {
        let configured = self
            .extra
            .get("catch_up_window_seconds")
            .and_then(|value| match value {
                Value::Number(number) => number.as_i64(),
                Value::String(text) => text.trim().parse::<i64>().ok(),
                _ => None,
            })
            .map(|seconds| seconds.clamp(0, catch_up::MAX_CATCH_UP_WINDOW_SECONDS as i64) as u64);
        configured.unwrap_or(self.config.catch_up_window_seconds)
    }

    fn approval_require_sender(&self) -> bool {
        match self.extra.get("approval_require_sender") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            Some(Value::Number(number)) => number.as_f64() != Some(0.0),
            _ => true,
        }
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    #[must_use]
    pub fn with_sync_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.config.sync_timeout_ms = timeout_ms;
        self
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        if let Some(configured) = extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("MATRIX_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.client = client;
        }
        self.extra = extra;
        self
    }

    #[must_use]
    pub fn with_env(mut self, env: AuthzEnv) -> Self {
        self.authz_env = Some(env);
        self
    }

    fn env_value(&self, name: &str) -> Option<String> {
        match &self.authz_env {
            Some(env) => env(name),
            None => hermes_config::credentials::get(name),
        }
    }

    fn inviter_authorized(&self, inviter: &str, room_id: &str) -> bool {
        self.user_authorized(inviter, room_id)
    }

    fn user_authorized(&self, user_id: &str, room_id: &str) -> bool {
        if user_id.trim().is_empty() {
            return false;
        }
        let mut source = SessionSource::new(PlatformId::new("matrix"), room_id);
        source.chat_type = ChatType::Dm;
        source.user_id = Some(user_id.to_owned());
        let env = |name: &str| self.env_value(name);
        let platform_config = PlatformConfig {
            enabled: true,
            enabled_explicit: true,
            extra: self.extra.clone(),
        };
        is_authorized_with_config(&source, &authz_names(), None, &env, Some(&platform_config))
    }

    fn choice_for_reaction(emoji: &str) -> Option<&'static str> {
        APPROVAL_REACTION_CHOICES
            .iter()
            .find(|(_, candidate)| *candidate == emoji)
            .map(|(choice, _)| *choice)
    }

    fn reaction_for_choice(choice: &str) -> Option<&'static str> {
        APPROVAL_REACTION_CHOICES
            .iter()
            .find(|(candidate, _)| *candidate == choice)
            .map(|(_, emoji)| *emoji)
    }

    async fn redact_approval_reactions(&self, prompt: &MatrixApprovalPrompt) {
        for choice in &prompt.offered {
            if let Some(emoji) = Self::reaction_for_choice(choice) {
                let _ = self
                    .remove_reaction(&prompt.room_id, &prompt.message_id, emoji)
                    .await;
            }
        }
    }

    /// Send a reaction-driven approval prompt and register it for the live
    /// [`crate::approval::ApprovalRegistry`] waiter. The bot seeds one reaction per offered tier.
    pub async fn send_approval_card(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        let mut offered = Vec::new();
        if card.allow_once {
            offered.push("once".to_owned());
        }
        if card.allow_session {
            offered.push("session".to_owned());
        }
        if card.allow_permanent {
            offered.push("always".to_owned());
        }
        offered.push("deny".to_owned());
        let mut lines = vec![format!("⚠️ Approval required\n\n{}", card.command)];
        if let Some(description) = card
            .description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            lines.push(description.to_owned());
        }
        lines.push(String::new());
        lines.push("React to this message to answer:".to_owned());
        for choice in &offered {
            if let Some(emoji) = Self::reaction_for_choice(choice) {
                let label = match choice.as_str() {
                    "once" => "Approve once",
                    "session" => "Approve for session",
                    "always" => "Always allow",
                    _ => "Deny",
                };
                lines.push(format!("{emoji} {label}"));
            }
        }
        let result = self.send(chat_id, &lines.join("\n"), None, metadata).await;
        if !result.success {
            return result;
        }
        let Some(message_id) = result.message_id.clone() else {
            return SendResult::failed(
                "Matrix approval prompt had no event id",
                SendErrorKind::Unknown,
            );
        };
        {
            let mut prompts = self
                .approval_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            prompts.insert(
                message_id.clone(),
                MatrixApprovalPrompt {
                    room_id: chat_id.to_owned(),
                    message_id: message_id.clone(),
                    request_id: card.request_id.clone(),
                    offered: offered.clone(),
                    requester_id: Self::picker_requester(metadata),
                },
            );
        }
        for choice in &offered {
            if let Some(emoji) = Self::reaction_for_choice(choice) {
                let _ = self.react(chat_id, &message_id, emoji).await;
            }
        }
        result
    }

    async fn retire_approval_card_inner(&self, request_id: &str, notice: &str) {
        let prompt = {
            let mut prompts = self
                .approval_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = prompts
                .iter()
                .find(|(_, prompt)| prompt.request_id == request_id)
                .map(|(key, _)| key.clone());
            key.and_then(|key| prompts.remove(&key))
        };
        let Some(prompt) = prompt else {
            return;
        };
        self.redact_approval_reactions(&prompt).await;
        if !notice.trim().is_empty() {
            let _ = self
                .send(&prompt.room_id, notice, Some(&prompt.message_id), None)
                .await;
        }
    }

    async fn handle_reactions(&self, payload: &Value, bot_user_id: &str) {
        let Some(join) = payload
            .get("rooms")
            .and_then(|rooms| rooms.get("join"))
            .and_then(Value::as_object)
        else {
            return;
        };
        for (room_id, room) in join {
            let Some(events) = room
                .get("timeline")
                .and_then(|timeline| timeline.get("events"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for event in events {
                if event.get("type").and_then(Value::as_str) != Some("m.reaction") {
                    continue;
                }
                let Some(event_id) = event.get("event_id").and_then(Value::as_str) else {
                    continue;
                };
                let sender = event
                    .get("sender")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if sender == bot_user_id {
                    continue;
                }
                {
                    let mut seen = self
                        .seen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !seen.insert(event_id) {
                        continue;
                    }
                }
                let Some(relates) = event
                    .get("content")
                    .and_then(|content| content.get("m.relates_to"))
                else {
                    continue;
                };
                if relates.get("rel_type").and_then(Value::as_str) != Some("m.annotation") {
                    continue;
                }
                let Some(target) = relates.get("event_id").and_then(Value::as_str) else {
                    continue;
                };
                let emoji = relates
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let prompt = {
                    let prompts = self
                        .approval_prompts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    prompts.get(target).cloned()
                };
                let Some(prompt) = prompt else {
                    self.handle_picker_reaction(room_id, target, emoji, sender)
                        .await;
                    continue;
                };
                if prompt.room_id != *room_id {
                    continue;
                }
                let Some(choice) = Self::choice_for_reaction(emoji) else {
                    continue;
                };
                if !prompt.offered.iter().any(|offered| offered == choice) {
                    let _ = self
                        .send(
                            &prompt.room_id,
                            "That reaction is not an option for this approval.",
                            Some(target),
                            None,
                        )
                        .await;
                    continue;
                }
                if !self.user_authorized(sender, room_id) {
                    let _ = self
                        .send(
                            &prompt.room_id,
                            "You are not authorized to answer this approval.",
                            Some(target),
                            None,
                        )
                        .await;
                    continue;
                }
                if self.approval_require_sender()
                    && let Some(requester) = prompt.requester_id.as_deref()
                    && requester != sender
                {
                    let _ = self
                        .send(
                            &prompt.room_id,
                            picker::PICKER_NOT_REQUESTER,
                            Some(target),
                            None,
                        )
                        .await;
                    continue;
                }
                let Some((_, prompt_choice)) = crate::approval::prompt_choice(choice) else {
                    continue;
                };
                let registry = self
                    .approval_registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let Some(registry) = registry else {
                    continue;
                };
                match registry.resolve_request_for_actor(
                    &prompt.request_id,
                    prompt_choice,
                    sender,
                    &[],
                    true,
                ) {
                    Err(refusal) => {
                        let _ = self
                            .send(&prompt.room_id, &refusal.text(), Some(target), None)
                            .await;
                    }
                    Ok(None) => {
                        self.approval_prompts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(target);
                        self.redact_approval_reactions(&prompt).await;
                    }
                    Ok(Some(_)) => {
                        self.approval_prompts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(target);
                        self.redact_approval_reactions(&prompt).await;
                    }
                }
            }
        }
    }

    async fn join_invite(
        &self,
        room_id: &str,
        inviter: &str,
        is_direct: bool,
    ) -> Result<(), MatrixError> {
        let path = format!("/_matrix/client/v3/join/{}", Self::encode_segment(room_id));
        self.request(
            reqwest::Method::POST,
            &path,
            Some(&json!({})),
            Duration::from_secs(30),
        )
        .await?;
        if is_direct && !inviter.trim().is_empty() {
            self.record_direct_room(room_id, inviter).await;
        }
        Ok(())
    }

    async fn record_direct_room(&self, room_id: &str, inviter: &str) {
        let Some(user_id) = self.user_id() else {
            return;
        };
        let path = format!(
            "/_matrix/client/v3/user/{}/account_data/m.direct",
            Self::encode_segment(&user_id)
        );
        let mut direct = match self
            .request(reqwest::Method::GET, &path, None, Duration::from_secs(15))
            .await
        {
            Ok(value) if value.is_object() => value,
            Ok(_) => json!({}),
            Err(error) if error.status == 404 => json!({}),
            Err(_) => return,
        };
        let Some(map) = direct.as_object_mut() else {
            return;
        };
        let entry = map.entry(inviter.to_owned()).or_insert_with(|| json!([]));
        if let Some(rooms) = entry.as_array_mut()
            && !rooms.iter().any(|room| room.as_str() == Some(room_id))
        {
            rooms.push(json!(room_id));
        } else if !entry.is_array() {
            *entry = json!([room_id]);
        }
        let _ = self
            .request(
                reqwest::Method::PUT,
                &path,
                Some(&direct),
                Duration::from_secs(15),
            )
            .await;
    }

    pub fn user_id(&self) -> Option<String> {
        self.user_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn token(&self) -> String {
        self.access_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn homeserver(&self) -> &str {
        self.config.homeserver.trim_end_matches('/')
    }

    fn encode_segment(segment: &str) -> String {
        let mut out = String::with_capacity(segment.len());
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    fn next_txn(&self) -> String {
        let counter = self.txn.fetch_add(1, Ordering::Relaxed);
        format!("hermes-{counter}-{}", uuid::Uuid::new_v4().simple())
    }

    fn redact(&self, text: &str) -> String {
        let token = self.token();
        if token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&token, "<redacted>")
        }
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, MatrixError> {
        let url = format!("{}{}", self.homeserver(), path);
        let mut request = self
            .client
            .request(method, &url)
            .timeout(timeout)
            .header("Accept", "application/json");
        let token = self.token();
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| MatrixError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(payload);
        }
        let errcode = payload
            .get("errcode")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_owned();
        let retry_after = payload
            .get("retry_after_ms")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0)
            .or(retry_header);
        Err(MatrixError {
            status,
            errcode,
            message,
            retry_after,
        })
    }

    fn send_result(&self, result: Result<Value, MatrixError>) -> SendResult {
        match result {
            Ok(payload) => SendResult::ok(
                payload
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_event(
        &self,
        room_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<Value, MatrixError> {
        let txn = self.next_txn();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/{}/{}",
            Self::encode_segment(room_id),
            Self::encode_segment(event_type),
            txn
        );
        self.request(
            reqwest::Method::PUT,
            &path,
            Some(content),
            Duration::from_secs(45),
        )
        .await
    }

    fn build_text_content(text: &str) -> Value {
        let mut content = json!({"msgtype": "m.text", "body": text});
        if let Some(formatted) = render_matrix_html(text) {
            content["format"] = json!("org.matrix.custom.html");
            content["formatted_body"] = json!(formatted);
        }
        let mentions: Vec<String> = {
            static MENTION: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?:^|[^\w/])@([A-Za-z0-9._=\-/+]+:[A-Za-z0-9.:\-]+)").unwrap()
            });
            let mut found: Vec<String> = MENTION
                .captures_iter(text)
                .filter_map(|capture| capture.get(1).map(|m| format!("@{}", m.as_str())))
                .collect();
            found.sort();
            found.dedup();
            found
        };
        if !mentions.is_empty() {
            content["m.mentions"] = json!({"user_ids": mentions});
        }
        content
    }

    fn apply_relations(content: &mut Value, reply_to: Option<&str>, metadata: Option<&Value>) {
        let thread_id = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
        if let Some(reply_to) = reply_to.filter(|value| !value.trim().is_empty()) {
            content["m.relates_to"] = json!({"m.in_reply_to": {"event_id": reply_to}});
        }
        if let Some(thread_id) = thread_id {
            let relates = content
                .as_object_mut()
                .and_then(|object| object.get_mut("m.relates_to"))
                .and_then(Value::as_object_mut);
            if let Some(relates) = relates {
                relates.insert("rel_type".to_owned(), json!("m.thread"));
                relates.insert("event_id".to_owned(), json!(thread_id));
                relates.insert("is_falling_back".to_owned(), json!(true));
                relates
                    .entry("m.in_reply_to".to_owned())
                    .or_insert_with(|| json!({"event_id": reply_to.unwrap_or(&thread_id)}));
            } else {
                content["m.relates_to"] = json!({
                    "rel_type": "m.thread",
                    "event_id": thread_id,
                    "is_falling_back": true,
                    "m.in_reply_to": {"event_id": reply_to.unwrap_or(&thread_id)},
                });
            }
        }
    }

    fn validate_outbound_media(&self, location: &str) -> Option<SendResult> {
        let policy = self.media_policy.as_ref()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        if policy.validate(location, now).is_none() {
            return Some(SendResult::failed(
                format!("media delivery blocked by policy: {location}"),
                SendErrorKind::Forbidden,
            ));
        }
        None
    }

    fn download_policy(&self) -> FetchPolicy {
        FetchPolicy {
            allow_private: self.allow_private_urls,
            fake_ip_ranges: Vec::new(),
            max_bytes: self.config.max_media_bytes,
            require_slack_cdn: false,
            max_redirects: 3,
            proxy_platform_env: Some("MATRIX_PROXY"),
            configured_proxy: self
                .extra
                .get("proxy_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            ..FetchPolicy::default()
        }
    }

    async fn upload_media_bytes(
        &self,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> Result<String, MatrixError> {
        let api = self.homeserver();
        let url = format!("{api}/_matrix/media/v3/upload");
        let response = self
            .client
            .post(url)
            .query(&[("filename", filename)])
            .bearer_auth(self.token())
            .header("Content-Type", mime)
            .body(bytes)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|error| MatrixError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(MatrixError {
                status,
                errcode: payload
                    .get("errcode")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                message: payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("upload failed")
                    .to_owned(),
                retry_after: None,
            });
        }
        payload
            .get("content_uri")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|uri| uri.starts_with("mxc://"))
            .ok_or_else(|| MatrixError::transport("upload response missing content_uri"))
    }

    /// Upload a media attachment and send it as an `m.image`/`m.file`/`m.audio`/`m.video` event.
    pub async fn send_media_with(
        &self,
        room_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let (bytes, filename, mime) = if location.starts_with("http://")
            || location.starts_with("https://")
        {
            match media::fetch_media(&self.client, location, None, &self.download_policy()).await {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .or_else(|| attachment.mime_type.clone())
                        .unwrap_or_else(|| "application/octet-stream".to_owned());
                    let filename = attachment
                        .file_name
                        .clone()
                        .or_else(|| {
                            location
                                .split('?')
                                .next()
                                .and_then(|url| url.rsplit('/').next())
                                .filter(|name| !name.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "attachment.bin".to_owned());
                    (fetched.bytes, filename, mime)
                }
                Err(error) => return SendResult::failed(error, SendErrorKind::BadFormat),
            }
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                );
            }
            if let Some(blocked) = self.validate_outbound_media(path_text) {
                return blocked;
            }
            let Ok(bytes) = std::fs::read(path) else {
                return SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                );
            };
            if bytes.len() as u64 > self.config.max_media_bytes {
                return SendResult::failed(
                    format!(
                        "Media file exceeds Matrix limit ({} > {} bytes)",
                        bytes.len(),
                        self.config.max_media_bytes
                    ),
                    SendErrorKind::TooLong,
                );
            }
            let filename = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "attachment.bin".to_owned());
            let mime = attachment
                .mime_type
                .clone()
                .unwrap_or_else(|| mime_for_filename(&filename).to_owned());
            (bytes, filename, mime)
        };
        let size = bytes.len();
        let mut upload_data = bytes;
        let mut encrypted_file = None;
        if self.room_needs_encrypted_upload(room_id).await {
            let Some(crypto) = self.crypto.clone() else {
                return SendResult::failed(
                    "Matrix: attachment encryption failed: no decryptor attached",
                    SendErrorKind::Unknown,
                );
            };
            match crypto.encrypt_attachment(&upload_data).await {
                Ok((ciphertext, metadata)) if metadata.is_object() => {
                    upload_data = ciphertext;
                    encrypted_file = Some(metadata);
                }
                Ok(_) => {
                    return SendResult::failed(
                        "Matrix: attachment encryption failed: invalid encrypted file metadata",
                        SendErrorKind::Unknown,
                    );
                }
                Err(error) => {
                    eprintln!("[matrix] attachment encryption failed: {error}");
                    return SendResult::failed(
                        format!("Matrix: attachment encryption failed: {error}"),
                        SendErrorKind::Unknown,
                    );
                }
            }
        }
        let mxc = match self.upload_media_bytes(upload_data, &filename, &mime).await {
            Ok(uri) => uri,
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                return failed;
            }
        };
        let msgtype = match attachment.kind {
            MessageType::Photo => "m.image",
            MessageType::Video => "m.video",
            MessageType::Audio | MessageType::Voice => "m.audio",
            _ => "m.file",
        };
        let mut content = json!({
            "msgtype": msgtype,
            "body": caption.filter(|value| !value.trim().is_empty()).unwrap_or(&filename),
            "info": {"mimetype": mime, "size": size},
        });
        if let Some(encrypted) = encrypted_file {
            let Some(file) = e2ee::encrypted_file_with_url(encrypted, &mxc) else {
                return SendResult::failed(
                    "Matrix: attachment encryption failed: invalid encrypted file metadata",
                    SendErrorKind::Unknown,
                );
            };
            content["file"] = file;
        } else {
            content["url"] = json!(mxc);
        }
        if attachment.kind == MessageType::Voice {
            content["org.matrix.msc3245.voice"] = json!({});
        }
        Self::apply_relations(&mut content, reply_to, metadata);
        self.send_result(self.send_event(room_id, "m.room.message", &content).await)
    }

    /// Send a batch of `(location, alt)` images one message at a time, adding an `(i/n)`
    /// suffix to non-empty captions when the batch has more than one image.
    pub async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let total = images.len();
        let mut delivered = false;
        for (index, (location, alt_text)) in images.iter().enumerate() {
            let alt = alt_text.trim();
            let caption = if !alt.is_empty() && total > 1 {
                format!("{alt} ({}/{total})", index + 1)
            } else if !alt.is_empty() {
                alt.to_owned()
            } else {
                String::new()
            };
            let attachment = MediaAttachment {
                kind: MessageType::Photo,
                location: location.clone(),
                mime_type: None,
                file_name: None,
            };
            let result = self
                .send_media_with(
                    chat_id,
                    &attachment,
                    (!caption.is_empty()).then_some(caption.as_str()),
                    None,
                    metadata,
                )
                .await;
            delivered |= result.success;
        }
        if delivered {
            SendResult::ok(None)
        } else {
            SendResult::failed("all images failed to send", SendErrorKind::Unknown)
        }
    }

    /// Whether an outbound upload to *room_id* must be encrypted: E2EE enabled, a decryptor
    /// loaded, and the state store says the room is encrypted.
    async fn room_needs_encrypted_upload(&self, room_id: &str) -> bool {
        if !self.e2ee_active() {
            return false;
        }
        self.crypto_state.is_encrypted(room_id).await
    }

    /// Download and cache an event's `mxc://` attachments into `<profile>/cache/...`.
    pub async fn cache_event_media(&self, event: &mut MessageEvent) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let mut notices = Vec::new();
        for attachment in &mut event.media {
            let Some(rest) = attachment.location.strip_prefix("mxc://") else {
                continue;
            };
            let Some((server, media_id)) = rest.split_once('/') else {
                notices.push("attachment: malformed mxc URL".to_owned());
                continue;
            };
            let original_mxc = attachment.location.clone();
            let encrypted_media = self
                .encrypted_media
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&original_mxc);
            let encrypted = match encrypted_media {
                Some(None) => {
                    eprintln!(
                        "[matrix] Encrypted media event missing decryption metadata for {media_id}"
                    );
                    notices.push(format!(
                        "{media_id}: encrypted media is missing decryption metadata"
                    ));
                    continue;
                }
                Some(Some(metadata)) => {
                    let Some(crypto) = self.crypto.clone() else {
                        notices.push(format!("{media_id}: no E2EE decryptor is attached"));
                        continue;
                    };
                    Some((crypto, metadata))
                }
                None => None,
            };
            let server = Self::encode_segment(server);
            let media_id = Self::encode_segment(media_id);
            let url = format!(
                "{}/_matrix/client/v1/media/download/{server}/{media_id}",
                self.homeserver()
            );
            let bearer = format!("Bearer {}", self.token());
            match media::fetch_media_with_headers(
                &self.client,
                &url,
                &[("Authorization", bearer.as_str())],
                &self.download_policy(),
            )
            .await
            {
                Ok(fetched) => {
                    let bytes = if let Some((crypto, metadata)) = encrypted.as_ref() {
                        match crypto.decrypt_attachment(&fetched.bytes, metadata).await {
                            Ok(plaintext) => plaintext,
                            Err(error) => {
                                eprintln!(
                                    "[matrix] Failed to decrypt inbound media {media_id}: {error}"
                                );
                                notices.push(format!("{media_id}: {error}"));
                                continue;
                            }
                        }
                    } else {
                        fetched.bytes
                    };
                    let mime = fetched
                        .content_type
                        .or_else(|| attachment.mime_type.clone());
                    let kind = match attachment.kind {
                        MessageType::Photo => MediaKind::Image,
                        MessageType::Video => MediaKind::Video,
                        MessageType::Audio | MessageType::Voice => MediaKind::Audio,
                        _ => mime
                            .as_deref()
                            .map_or(MediaKind::Document, MediaKind::from_mime),
                    };
                    let ext = attachment
                        .file_name
                        .as_deref()
                        .and_then(|name| Path::new(name).extension().and_then(|e| e.to_str()))
                        .map(|ext| format!(".{ext}"))
                        .unwrap_or_else(|| {
                            media::extension_for_mime(mime.as_deref().unwrap_or(""), ".bin")
                        });
                    match media::cache_media_bytes(&profile, kind, &ext, &bytes) {
                        Ok(path) => {
                            attachment.mime_type = mime;
                            attachment.location = path.to_string_lossy().into_owned();
                        }
                        Err(error) => {
                            notices.push(format!("{media_id}: cache write failed: {error}"))
                        }
                    }
                }
                Err(error) => notices.push(format!("{media_id}: {error}")),
            }
        }
        if !notices.is_empty() {
            let block = format!(
                "[Matrix attachment notice]\n{}",
                notices
                    .iter()
                    .map(|notice| format!("- {notice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            event.text = if event.text.trim().is_empty() {
                block
            } else {
                format!("{block}\n\n{}", event.text)
            };
        }
    }

    async fn fetch_sync(
        &self,
        since: Option<&str>,
        full_state: bool,
    ) -> Result<Value, MatrixError> {
        let mut url = reqwest::Url::parse(&format!("{}/_matrix/client/v3/sync", self.homeserver()))
            .map_err(|error| MatrixError::transport(error.to_string()))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("timeout", &self.config.sync_timeout_ms.to_string());
            if let Some(since) = since {
                query.append_pair("since", since);
            }
            if full_state {
                query.append_pair("full_state", "true");
            }
            query.append_pair("filter", r#"{"room":{"timeline":{"limit":50}}}"#);
        }
        let response = self
            .client
            .get(url)
            .bearer_auth(self.token())
            .timeout(Duration::from_millis(self.config.sync_timeout_ms + 15_000))
            .send()
            .await
            .map_err(|error| MatrixError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(MatrixError {
                status,
                errcode: payload
                    .get("errcode")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                message: payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("sync failed")
                    .to_owned(),
                retry_after: None,
            });
        }
        Ok(payload)
    }

    #[cfg(test)]
    async fn run_sync_once(
        &self,
        since: Option<&str>,
        inbound: &InboundSender,
    ) -> Result<Option<String>, MatrixError> {
        let payload = self.fetch_sync(since, false).await?;
        self.process_sync_payload(&payload, inbound, None, false)
            .await
    }

    async fn run_sync_once_with(
        &self,
        since: Option<&str>,
        inbound: &InboundSender,
        catch_up: &mut catch_up::CatchUpRuntime,
        persist: bool,
    ) -> Result<Option<String>, MatrixError> {
        let payload = self.fetch_sync(since, false).await?;
        self.process_sync_payload(&payload, inbound, Some(catch_up), persist)
            .await
    }

    /// Decrypt `m.room.encrypted` timeline events through the injected crypto seam, seed room
    /// encryption state and collect encrypted-media metadata for the download/cache phase.
    async fn parse_sync_events_with_crypto(
        &self,
        payload: &Value,
        bot_user_id: &str,
    ) -> Vec<MessageEvent> {
        let mut effective = payload.clone();
        let decryptor = if self.e2ee_active() {
            self.crypto.clone()
        } else {
            None
        };
        if let Some(join) = effective
            .pointer_mut("/rooms/join")
            .and_then(Value::as_object_mut)
        {
            let mut media_updates: Vec<(String, Option<e2ee::EncryptedMediaMetadata>)> = Vec::new();
            for (room_id, room) in join.iter_mut() {
                let mut encryption_info = None;
                for key in ["state", "timeline"] {
                    for event in room
                        .get(key)
                        .and_then(|section| section.get("events"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if event.get("type").and_then(Value::as_str) == Some("m.room.encryption")
                            && let Some(content) = event.get("content")
                        {
                            encryption_info = Some(content.clone());
                        }
                    }
                }
                if let Some(info) = encryption_info {
                    self.crypto_state.remember_encryption_info(room_id, info);
                }
                let Some(events) = room
                    .pointer_mut("/timeline/events")
                    .and_then(Value::as_array_mut)
                else {
                    continue;
                };
                for event in events.iter_mut() {
                    if event.get("type").and_then(Value::as_str) != Some("m.room.encrypted") {
                        continue;
                    }
                    let Some(crypto) = decryptor.as_ref() else {
                        continue;
                    };
                    let original = event.clone();
                    let event_id = original
                        .get("event_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    match crypto.decrypt_room_event(room_id, &original).await {
                        Ok(Some(mut decrypted)) => {
                            if let Some(object) = decrypted.as_object_mut() {
                                for key in ["event_id", "sender", "origin_server_ts"] {
                                    if !object.contains_key(key)
                                        && let Some(value) = original.get(key)
                                    {
                                        object.insert(key.to_owned(), value.clone());
                                    }
                                }
                            }
                            *event = decrypted;
                        }
                        Ok(None) => {
                            eprintln!(
                                "[matrix] could not decrypt event {event_id} in {room_id}: no room key"
                            );
                        }
                        Err(error) => {
                            eprintln!(
                                "[matrix] failed to decrypt event {event_id} in {room_id}: {error}"
                            );
                        }
                    }
                }
                for event in events.iter() {
                    let Some(content) = event.get("content") else {
                        continue;
                    };
                    let msgtype = content.get("msgtype").and_then(Value::as_str).unwrap_or("");
                    if !matches!(msgtype, "m.image" | "m.file" | "m.audio" | "m.video") {
                        continue;
                    }
                    let Some(file) = content.get("file").filter(|file| file.is_object()) else {
                        continue;
                    };
                    let Some(url) = file.get("url").and_then(Value::as_str) else {
                        continue;
                    };
                    let event_id = event.get("event_id").and_then(Value::as_str).unwrap_or("");
                    if !url.starts_with("mxc://") {
                        eprintln!(
                            "[matrix] Rejecting inbound encrypted media {event_id} with non-MXC URL"
                        );
                        continue;
                    }
                    let parsed = e2ee::parse_encrypted_media_metadata(file);
                    if parsed.is_none() {
                        eprintln!(
                            "[matrix] Encrypted media event missing decryption metadata for {event_id}"
                        );
                    }
                    media_updates.push((url.to_owned(), parsed));
                }
            }
            if !media_updates.is_empty() {
                let mut map = self
                    .encrypted_media
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if map.len().saturating_add(media_updates.len()) > 512 {
                    map.clear();
                }
                for (url, metadata) in media_updates {
                    map.insert(url, metadata);
                }
            }
        }
        parse_sync(&effective, bot_user_id, &self.config, &self.extra)
    }

    async fn process_sync_payload(
        &self,
        payload: &Value,
        inbound: &InboundSender,
        mut catch_up: Option<&mut catch_up::CatchUpRuntime>,
        persist: bool,
    ) -> Result<Option<String>, MatrixError> {
        let next_batch = payload
            .get("next_batch")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if persist
            && let Some(runtime) = catch_up.as_deref()
            && runtime.window > 0
            && !runtime.user_id.is_empty()
            && let Some(profile) = self.profile.as_deref()
            && let Some(token) = next_batch.as_deref()
            && let Err(error) =
                catch_up::save_checkpoint(profile, &runtime.user_id, token, self.now_secs())
        {
            eprintln!(
                "[matrix] could not save catch-up checkpoint {}: {error}",
                catch_up::checkpoint_path(profile).display()
            );
        }
        let limited = catch_up::limited_timeline_rooms(payload);
        if !limited.is_empty() {
            eprintln!(
                "[matrix] limited catch-up timelines (gaps not recovered): {}",
                limited.join(", ")
            );
        }
        {
            let mut warned = self
                .warned_encrypted_rooms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for warning in e2ee::encrypted_drop_warnings(
                payload,
                self.e2ee_active(),
                self.config.e2ee_mode,
                &mut warned,
            ) {
                eprintln!("{warning}");
            }
        }
        if let Some(join) = payload.pointer("/rooms/join").and_then(Value::as_object) {
            self.crypto_state.set_joined_rooms(join.keys().cloned());
        }
        let bot_user_id = self.user_id().unwrap_or_default();
        let auto_join = match self.extra.get("auto_join_invites") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            _ => true,
        };
        if auto_join {
            for invite in pending_invites(payload, &bot_user_id) {
                if !self.inviter_authorized(&invite.inviter, &invite.room_id) {
                    eprintln!(
                        "[matrix] rejecting invite to {} from unauthorized inviter {}",
                        invite.room_id, invite.inviter
                    );
                    continue;
                }
                if let Err(error) = self
                    .join_invite(&invite.room_id, &invite.inviter, invite.is_direct)
                    .await
                {
                    eprintln!(
                        "[matrix] failed to join invite {}: {}",
                        invite.room_id,
                        self.redact(&error.to_string())
                    );
                }
            }
        }
        self.handle_reactions(payload, &bot_user_id).await;
        let events = self
            .parse_sync_events_with_crypto(payload, &bot_user_id)
            .await;
        for mut event in events {
            let event_id = event.message_id.clone().unwrap_or_default();
            {
                let mut seen = self
                    .seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !seen.insert(&event_id) {
                    continue;
                }
            }
            if let Some(runtime) = catch_up.as_deref_mut() {
                let exempt = runtime.take_exemption(&event_id);
                if !exempt
                    && let Some(timestamp) = event.timestamp
                    && timestamp < runtime.startup_ts - 5.0
                {
                    runtime.count_skip(runtime.startup_ts - timestamp);
                    continue;
                }
            }
            if !event.media.is_empty() {
                self.cache_event_media(&mut event).await;
            }
            if inbound.send(event).await.is_err() {
                break;
            }
        }
        Ok(next_batch)
    }
}

fn mime_for_filename(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("ogg" | "opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt" | "md") => "text/plain",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Inbound normalization
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MatrixNormalizeOptions<'a> {
    pub is_dm: bool,
    pub bot_user_id: &'a str,
    pub require_mention: bool,
    pub thread_require_mention: bool,
    pub free_response: bool,
    pub auto_thread: bool,
    pub session_scope: &'a str,
    pub process_notices: bool,
}

fn strip_html(raw: &str) -> String {
    static BREAK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>|</p>|</div>").unwrap());
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    let with_breaks = BREAK.replace_all(raw, "\n");
    let plain = TAGS.replace_all(&with_breaks, "");
    plain
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_owned()
}

fn thread_root(content: &Value) -> Option<String> {
    let relates = content.get("m.relates_to")?;
    if relates.get("rel_type").and_then(Value::as_str) == Some("m.thread") {
        relates
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    } else {
        None
    }
}

fn reply_to_event(content: &Value) -> Option<String> {
    let relates = content.get("m.relates_to")?;
    relates
        .get("m.in_reply_to")
        .and_then(|reply| reply.get("event_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn split_reply_fallback(body: &str) -> (String, Option<String>) {
    if !body.starts_with("> ") {
        return (body.to_owned(), None);
    }
    let mut lines = body.lines();
    let mut quoted = Vec::new();
    let mut consumed = 0usize;
    for line in lines.by_ref() {
        if let Some(rest) = line.strip_prefix('>') {
            quoted.push(rest.trim_start().to_owned());
            consumed += line.len() + 1;
        } else {
            break;
        }
    }
    if quoted.is_empty() {
        return (body.to_owned(), None);
    }
    let rest = body.get(consumed..).unwrap_or("").trim_start().to_owned();
    (rest, Some(quoted.join("\n")))
}

fn strip_mention(body: &str, bot_user_id: &str) -> String {
    let mut cleaned = body.to_owned();
    if !bot_user_id.is_empty() {
        cleaned = cleaned.replace(bot_user_id, "");
        if let Some(localpart) = bot_user_id
            .strip_prefix('@')
            .and_then(|rest| rest.split(':').next())
            .filter(|local| !local.is_empty())
            && let Ok(pattern) = Regex::new(&format!(r"(?i)@{}\b", regex::escape(localpart)))
        {
            cleaned = pattern.replace_all(&cleaned, "").into_owned();
        }
    }
    static SPACING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());
    SPACING.replace_all(cleaned.trim(), " ").trim().to_owned()
}

fn content_mentions_bot(content: &Value, body: &str, bot_user_id: &str) -> bool {
    if bot_user_id.is_empty() {
        return false;
    }
    if let Some(user_ids) = content
        .get("m.mentions")
        .and_then(|mentions| mentions.get("user_ids"))
        .and_then(Value::as_array)
        && user_ids.iter().any(|id| id.as_str() == Some(bot_user_id))
    {
        return true;
    }
    if body.contains(bot_user_id) {
        return true;
    }
    if let Some(formatted) = content.get("formatted_body").and_then(Value::as_str)
        && formatted.contains(&format!("matrix.to/#/{bot_user_id}"))
    {
        return true;
    }
    if let Some(localpart) = bot_user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split(':').next())
        .filter(|local| !local.is_empty())
        && Regex::new(&format!(r"(?i)\b{}\b", regex::escape(localpart)))
            .is_ok_and(|pattern| pattern.is_match(body))
    {
        return true;
    }
    false
}

fn looks_like_filename(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) || trimmed.len() > 128 {
        return false;
    }
    Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| !ext.is_empty() && ext.len() <= 8)
}

/// Normalize one Matrix room event into a gateway event, applying mention/thread/reply policy.
pub fn message_event(
    room_id: &str,
    event: &Value,
    options: &MatrixNormalizeOptions<'_>,
) -> Option<MessageEvent> {
    let event_id = event.get("event_id").and_then(Value::as_str)?;
    let sender = event.get("sender").and_then(Value::as_str)?;
    if !options.bot_user_id.is_empty() && sender == options.bot_user_id {
        return None;
    }
    let room_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("m.room.message");
    if room_type != "m.room.message" {
        return None;
    }
    let content = event.get("content")?;
    let relates = content.get("m.relates_to");
    if relates
        .and_then(|relates| relates.get("rel_type"))
        .and_then(Value::as_str)
        == Some("m.replace")
    {
        return None;
    }
    let msgtype = content
        .get("msgtype")
        .and_then(Value::as_str)
        .unwrap_or("m.text");
    if msgtype == "m.notice" && !options.process_notices {
        return None;
    }
    let body = content
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let body = if body.is_empty() {
        content
            .get("formatted_body")
            .and_then(Value::as_str)
            .map(strip_html)
            .unwrap_or_default()
    } else {
        body
    };
    let (mut text, reply_to_text) = split_reply_fallback(&body);
    let reply_to = reply_to_event(content);
    let is_media =
        msgtype == "m.image" || msgtype == "m.file" || msgtype == "m.audio" || msgtype == "m.video";
    let mut media = Vec::new();
    let mut message_type = MessageType::Text;
    if is_media {
        let url = content
            .get("url")
            .or_else(|| content.get("file").and_then(|file| file.get("url")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if url.starts_with("mxc://") {
            let info = content.get("info").cloned().unwrap_or(Value::Null);
            let mime = info
                .get("mimetype")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let kind = match msgtype {
                "m.image" => MessageType::Photo,
                "m.video" => MessageType::Video,
                "m.audio" => {
                    if content.get("org.matrix.msc3245.voice").is_some() {
                        MessageType::Voice
                    } else {
                        MessageType::Audio
                    }
                }
                _ => MessageType::Document,
            };
            media.push(MediaAttachment {
                kind,
                location: url,
                mime_type: mime,
                file_name: (!body.trim().is_empty()).then(|| body.trim().to_owned()),
            });
            message_type = match kind {
                MessageType::Photo => MessageType::Photo,
                MessageType::Video => MessageType::Video,
                MessageType::Audio => MessageType::Audio,
                MessageType::Voice => MessageType::Voice,
                _ => MessageType::Document,
            };
        }
        if looks_like_filename(&text) {
            text.clear();
        }
    }
    if text.is_empty() && media.is_empty() {
        return None;
    }
    let mentioned = content_mentions_bot(content, &body, options.bot_user_id);
    let has_thread = thread_root(content).is_some();
    if !options.is_dm {
        if options.require_mention
            && !options.free_response
            && !mentioned
            && !text.trim_start().starts_with('/')
            && !text.trim_start().starts_with('!')
        {
            return None;
        }
        if options.thread_require_mention && has_thread && !options.free_response && !mentioned {
            return None;
        }
    }
    if mentioned && options.require_mention {
        text = strip_mention(&text, options.bot_user_id);
    }
    let mut thread_id = thread_root(content);
    if thread_id.is_none() && !options.is_dm {
        let synthetic = options.session_scope == "thread"
            || (options.session_scope != "room" && options.auto_thread);
        if synthetic {
            thread_id = Some(event_id.to_owned());
        }
    }
    if text.starts_with('!') {
        // Matrix clients reserve `/` for local commands; typed `!command` reaches the gateway.
        if let Some(command) = text.strip_prefix('!') {
            let (name, rest) = command
                .split_once(char::is_whitespace)
                .map_or((command, ""), |(name, rest)| (name, rest.trim()));
            if !name.is_empty() {
                text = if rest.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {rest}")
                };
            }
        }
    }
    let has_media = !media.is_empty();
    let mut event_out =
        MessageEvent::text(SessionSource::new(PlatformId::new("matrix"), room_id), text);
    if has_media {
        event_out.message_type = message_type;
    }
    event_out.media = media;
    event_out.source.chat_type = if options.is_dm {
        ChatType::Dm
    } else {
        ChatType::Group
    };
    event_out.source.chat_name = Some(room_id.to_owned());
    event_out.source.user_id = Some(sender.to_owned());
    event_out.source.user_name = Some(
        sender
            .strip_prefix('@')
            .and_then(|rest| rest.split(':').next())
            .unwrap_or(sender)
            .to_owned(),
    );
    event_out.source.thread_id.clone_from(&thread_id);
    event_out.source.parent_chat_id = thread_id.as_ref().map(|_| room_id.to_owned());
    event_out.source.message_id = Some(event_id.to_owned());
    event_out.source.scope_id = room_id.split_once(':').map(|(_, server)| server.to_owned());
    event_out.message_id = Some(event_id.to_owned());
    event_out.reply_to_message_id = reply_to;
    event_out.reply_to_text = reply_to_text;
    #[allow(clippy::cast_precision_loss)]
    {
        event_out.timestamp = event
            .get("origin_server_ts")
            .and_then(Value::as_i64)
            .map(|ms| ms as f64 / 1000.0);
    }
    Some(event_out)
}

fn direct_rooms(sync: &Value) -> HashSet<String> {
    let mut rooms = HashSet::new();
    for event in sync
        .get("account_data")
        .and_then(|data| data.get("events"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if event.get("type").and_then(Value::as_str) != Some("m.direct") {
            continue;
        }
        if let Some(content) = event.get("content").and_then(Value::as_object) {
            for value in content.values() {
                for room in value.as_array().into_iter().flatten() {
                    if let Some(room) = room.as_str() {
                        rooms.insert(room.to_owned());
                    }
                }
            }
        }
    }
    rooms
}

fn room_member_count(sync: &Value, room_id: &str) -> Option<usize> {
    let room = sync.get("rooms")?.get("join")?.get(room_id)?;
    let mut members = HashSet::new();
    for key in ["state", "timeline"] {
        for event in room
            .get(key)
            .and_then(|section| section.get("events"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if event.get("type").and_then(Value::as_str) != Some("m.room.member") {
                continue;
            }
            let Some(state_key) = event.get("state_key").and_then(Value::as_str) else {
                continue;
            };
            let membership = event
                .get("content")
                .and_then(|content| content.get("membership"))
                .and_then(Value::as_str);
            if membership == Some("join") {
                members.insert(state_key.to_owned());
            } else if membership == Some("leave") {
                members.remove(state_key);
            }
        }
    }
    (!members.is_empty()).then_some(members.len())
}

/// Resolve a joined room's human display name from its state (`m.room.name`, then
/// `m.room.canonical_alias`), falling back to `None` when unnamed.
pub fn room_display_name(sync: &Value, room_id: &str) -> Option<String> {
    let room = sync.get("rooms")?.get("join")?.get(room_id)?;
    let mut name: Option<String> = None;
    let mut alias: Option<String> = None;
    for key in ["state", "timeline"] {
        for event in room
            .get(key)
            .and_then(|section| section.get("events"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match event.get("type").and_then(Value::as_str) {
                Some("m.room.name") => {
                    if let Some(found) = event
                        .pointer("/content/name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        name = Some(found.to_owned());
                    }
                }
                Some("m.room.canonical_alias") => {
                    if let Some(found) = event
                        .pointer("/content/alias")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        alias = Some(found.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    name.or(alias)
}

/// One pending room invite extracted from a `/sync` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixInvite {
    pub room_id: String,
    pub inviter: String,
    pub is_direct: bool,
}

/// Extract invited rooms from `/sync` `rooms.invite`, including the inviter and `is_direct`
/// signal so callers can authorize the inviter before joining.
pub fn pending_invites(sync: &Value, bot_user_id: &str) -> Vec<MatrixInvite> {
    if bot_user_id.is_empty() {
        return Vec::new();
    }
    let Some(invites) = sync
        .get("rooms")
        .and_then(|rooms| rooms.get("invite"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for (room_id, room) in invites {
        let mut inviter = String::new();
        let mut is_direct = false;
        for event in room
            .pointer("/invite_state/events")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if event.get("type").and_then(Value::as_str) != Some("m.room.member") {
                continue;
            }
            let state_key = event.get("state_key").and_then(Value::as_str).unwrap_or("");
            let membership = event
                .pointer("/content/membership")
                .and_then(Value::as_str)
                .unwrap_or("");
            if state_key == bot_user_id && membership == "invite" {
                if let Some(sender) = event.get("sender").and_then(Value::as_str) {
                    inviter = sender.to_owned();
                }
                is_direct = match event.pointer("/content/is_direct") {
                    Some(Value::Bool(flag)) => *flag,
                    Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
                    _ => false,
                };
                break;
            }
        }
        if !inviter.is_empty() {
            result.push(MatrixInvite {
                room_id: room_id.clone(),
                inviter,
                is_direct,
            });
        }
    }
    result
}

/// Parse a `/sync` response into normalized gateway events.
pub fn parse_sync(
    sync: &Value,
    bot_user_id: &str,
    config: &MatrixConfig,
    extra: &BTreeMap<String, Value>,
) -> Vec<MessageEvent> {
    let dm_rooms = direct_rooms(sync);
    let auto_thread = match extra.get("auto_thread") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        _ => config.auto_thread,
    };
    let mut events = Vec::new();
    let Some(join) = sync
        .get("rooms")
        .and_then(|rooms| rooms.get("join"))
        .and_then(Value::as_object)
    else {
        return events;
    };
    for (room_id, room) in join {
        let member_count = room_member_count(sync, room_id);
        let is_dm = member_count.is_some_and(|count| count <= 2) || dm_rooms.contains(room_id);
        if !is_dm && !config.allowed_rooms.is_empty() && !config.allowed_rooms.contains(room_id) {
            continue;
        }
        let free_response = is_dm || config.free_response_rooms.contains(room_id);
        let Some(timeline) = room
            .get("timeline")
            .and_then(|timeline| timeline.get("events"))
        else {
            continue;
        };
        let timeline = timeline.as_array().cloned().unwrap_or_default();
        let mut known_bodies: HashMap<String, String> = HashMap::new();
        for event in &timeline {
            if event.get("type").and_then(Value::as_str) == Some("m.room.message")
                && let Some(event_id) = event.get("event_id").and_then(Value::as_str)
                && let Some(body) = event
                    .get("content")
                    .and_then(|content| content.get("body"))
                    .and_then(Value::as_str)
            {
                known_bodies.insert(event_id.to_owned(), body.to_owned());
            }
        }
        let display_name = room_display_name(sync, room_id);
        for event in &timeline {
            let options = MatrixNormalizeOptions {
                is_dm,
                bot_user_id,
                require_mention: config.require_mention,
                thread_require_mention: config.thread_require_mention,
                free_response,
                auto_thread,
                session_scope: &config.session_scope,
                process_notices: config.process_notices,
            };
            if let Some(mut normalized) = message_event(room_id, event, &options) {
                if normalized.reply_to_text.is_none()
                    && let Some(reply_id) = normalized.reply_to_message_id.as_deref()
                    && let Some(text) = known_bodies.get(reply_id)
                {
                    normalized.reply_to_text = Some(text.clone());
                }
                if let Some(name) = display_name.as_deref() {
                    normalized.source.chat_name = Some(name.to_owned());
                }
                events.push(normalized);
            }
        }
    }
    events
}

#[async_trait]
impl Platform for MatrixPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("matrix")
    }

    fn attach_approval_registry(
        &self,
        registry: std::sync::Arc<crate::approval::ApprovalRegistry>,
    ) {
        *self
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn renders_approval_buttons(&self) -> bool {
        true
    }

    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_approval_card(chat_id, card, metadata).await
    }

    async fn retire_approval_card(&self, request_id: &str, notice: &str) {
        self.retire_approval_card_inner(request_id, notice).await;
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.config.max_message_length),
            length_unit: LengthUnit::Bytes,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if self.config.e2ee_mode == e2ee::E2eeMode::Required && self.crypto.is_none() {
            bail!(
                "Matrix: E2EE is required but no decryptor backend is available. {}. Refusing to connect — encrypted rooms would silently fail.",
                e2ee::E2EE_INSTALL_HINT
            );
        }
        if self.config.e2ee_mode == e2ee::E2eeMode::Optional && self.crypto.is_none() {
            eprintln!(
                "[matrix] E2EE optional but no decryptor backend is available. Continuing without encrypted-room support. {}",
                e2ee::E2EE_INSTALL_HINT
            );
        }
        let token = self.token();
        if !token.is_empty() {
            match self
                .request(
                    reqwest::Method::GET,
                    "/_matrix/client/v3/account/whoami",
                    None,
                    Duration::from_secs(30),
                )
                .await
            {
                Ok(payload) => {
                    if let Some(user_id) = payload.get("user_id").and_then(Value::as_str)
                        && !user_id.is_empty()
                    {
                        *self
                            .user_id
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(user_id.to_owned());
                    }
                    if let Some(device_id) = payload.get("device_id").and_then(Value::as_str)
                        && !device_id.is_empty()
                    {
                        *self
                            .device_id
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(device_id.to_owned());
                    }
                    self.setup_e2ee_cross_signing().await;
                    return Ok(true);
                }
                Err(error) if error.is_auth_failure() => {
                    return Err(anyhow::anyhow!(
                        "Matrix rejected the access token: {}",
                        self.redact(&error.to_string())
                    ));
                }
                Err(error) => {
                    return Err(anyhow::Error::new(error).context("Matrix whoami failed"));
                }
            }
        }
        // Password login.
        let mut body = json!({
            "type": "m.login.password",
            "identifier": {"type": "m.id.user", "user": self.config.user_id},
            "password": self.config.password,
            "initial_device_display_name": "Hermes Agent",
        });
        if !self.config.device_id.trim().is_empty() {
            body["device_id"] = json!(self.config.device_id.trim());
        }
        let payload = self
            .request(
                reqwest::Method::POST,
                "/_matrix/client/v3/login",
                Some(&body),
                Duration::from_secs(30),
            )
            .await
            .context("Matrix login failed")?;
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Matrix login response had no access_token"))?;
        *self
            .access_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = access_token.to_owned();
        if let Some(user_id) = payload.get("user_id").and_then(Value::as_str) {
            *self
                .user_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(user_id.to_owned());
        }
        if let Some(device_id) = payload.get("device_id").and_then(Value::as_str) {
            *self
                .device_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(device_id.to_owned());
        }
        self.setup_e2ee_cross_signing().await;
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        self.clear_picker_prompts();
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let window = self.catch_up_window();
        let user_id = self.user_id().unwrap_or_default();
        let startup_ts = self.now_secs();
        let mut runtime = catch_up::CatchUpRuntime::new(window, user_id.clone(), startup_ts);
        let persist = window > 0 && self.profile.is_some() && !user_id.is_empty();
        let mut since: Option<String> = None;
        let mut initial_reported = false;
        if let Some(profile) = self.profile.as_deref() {
            if window == 0 {
                if let Err(error) = catch_up::remove_checkpoint(profile) {
                    eprintln!(
                        "[matrix] could not remove disabled catch-up checkpoint {}: {error}",
                        catch_up::checkpoint_path(profile).display()
                    );
                }
            } else if persist
                && let Some((token, saved_at)) = catch_up::load_since(profile, &user_id)
            {
                let mut retries = 0usize;
                loop {
                    let fetched = tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        result = self.fetch_sync(Some(&token), true) => result,
                    };
                    match fetched {
                        Ok(payload) if payload.is_object() => {
                            let exemptions = catch_up::select_catch_up_ids(
                                &payload, startup_ts, window, saved_at, &user_id,
                            );
                            runtime.set_exemptions(exemptions);
                            let limited = catch_up::limited_timeline_rooms(&payload);
                            if !limited.is_empty() {
                                eprintln!(
                                    "[matrix] limited catch-up timelines (gaps not recovered): {}",
                                    limited.join(", ")
                                );
                            }
                            let next = self
                                .process_sync_payload(&payload, &inbound, Some(&mut runtime), true)
                                .await?;
                            if let Some(summary) =
                                runtime.report_initial_sync_with_e2ee(self.e2ee_active())
                            {
                                eprintln!("{summary}");
                            }
                            initial_reported = true;
                            if next.is_some() {
                                since = next;
                            }
                            break;
                        }
                        Ok(_) => {
                            eprintln!(
                                "[matrix] saved catch-up cursor rejected; falling back to initial sync"
                            );
                            break;
                        }
                        Err(error) => {
                            if catch_up::cursor_rejected(Some(error.status)) {
                                eprintln!(
                                    "[matrix] saved catch-up cursor rejected; falling back to initial sync"
                                );
                                break;
                            }
                            let rate_limited = catch_up::is_rate_limited(
                                Some(error.status),
                                error.errcode.as_deref(),
                            );
                            if catch_up::should_fail_connect_rate_limited(
                                rate_limited,
                                retries,
                                self.catch_up_retry_delays.len(),
                            ) {
                                bail!(
                                    "Matrix catch-up sync still rate-limited; the saved cursor is kept and the reconnect retries it: {}",
                                    self.redact(&error.to_string())
                                );
                            }
                            if retries >= self.catch_up_retry_delays.len() {
                                eprintln!(
                                    "[matrix] catch-up sync failed {} times; falling back to initial sync, so messages sent while the gateway was offline are not replayed: {}",
                                    retries + 1,
                                    self.redact(&error.to_string())
                                );
                                break;
                            }
                            let delay = self
                                .catch_up_retry_delays
                                .get(retries)
                                .copied()
                                .unwrap_or_default();
                            if !delay.is_zero() {
                                tokio::select! {
                                    () = shutdown.cancelled() => return Ok(()),
                                    () = stop.cancelled() => return Ok(()),
                                    () = tokio::time::sleep(delay) => {}
                                }
                            }
                            retries += 1;
                        }
                    }
                }
            }
        }
        let mut backoff = Duration::from_secs(1);
        loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            let result = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                result = self.run_sync_once_with(since.as_deref(), &inbound, &mut runtime, persist) => result,
            };
            match result {
                Ok(next) => {
                    if !initial_reported {
                        if let Some(summary) =
                            runtime.report_initial_sync_with_e2ee(self.e2ee_active())
                        {
                            eprintln!("{summary}");
                        }
                        initial_reported = true;
                    }
                    if let Some(summary) = runtime.flush_backlog() {
                        eprintln!("{summary}");
                    }
                    if next.is_some() {
                        since = next;
                    }
                    backoff = Duration::from_secs(1);
                }
                Err(error) if error.is_auth_failure() => {
                    bail!(
                        "Matrix rejected the access token: {}",
                        self.redact(&error.to_string())
                    );
                }
                Err(error) => {
                    eprintln!(
                        "[matrix] sync failed: {}; retrying in {backoff:?}",
                        self.redact(&error.to_string())
                    );
                    let wait = error
                        .retry_after
                        .map_or(backoff, |seconds| Duration::from_secs_f64(seconds.max(1.0)));
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(wait) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let limit = self.config.max_message_length.max(1);
        let chunks = chunk_markdown_message_with(content, limit, |part| part.len());
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let mut payload = Self::build_text_content(chunk);
            Self::apply_relations(
                &mut payload,
                if index == 0 { reply_to } else { None },
                metadata,
            );
            match self.send_event(chat_id, "m.room.message", &payload).await {
                Ok(response) => {
                    let id = response
                        .get("event_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(id) = id
                        && let Some(previous) = last_id.replace(id)
                    {
                        continuation.push(previous);
                    }
                }
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    failed.mark_partial_delivery(index, chunks.len());
                    return failed;
                }
            }
        }
        if continuation.is_empty() {
            SendResult::ok(last_id)
        } else {
            SendResult {
                success: true,
                message_id: last_id,
                continuation_message_ids: continuation,
                ..SendResult::default()
            }
        }
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        let new_content = Self::build_text_content(content);
        let formatted = new_content
            .get("formatted_body")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut payload = json!({
            "msgtype": "m.text",
            "body": format!("* {content}"),
            "m.new_content": new_content,
            "m.relates_to": {"rel_type": "m.replace", "event_id": message_id},
        });
        if let Some(formatted) = formatted {
            payload["format"] = json!("org.matrix.custom.html");
            payload["formatted_body"] = json!(format!("* {formatted}"));
        }
        self.send_result(self.send_event(chat_id, "m.room.message", &payload).await)
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let payload = json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": message_id,
                "key": emoji,
            }
        });
        match self.send_event(chat_id, "m.reaction", &payload).await {
            Ok(response) => {
                let event_id = response
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(event_id) = event_id.clone() {
                    self.reaction_events
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            (chat_id.to_owned(), message_id.to_owned(), emoji.to_owned()),
                            event_id,
                        );
                }
                SendResult::ok(event_id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let reaction_event = self
            .reaction_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(chat_id.to_owned(), message_id.to_owned(), emoji.to_owned()));
        let Some(reaction_event) = reaction_event else {
            return SendResult::failed(
                "no tracked reaction event to redact",
                SendErrorKind::NotFound,
            );
        };
        let txn = self.next_txn();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/redact/{}/{}",
            Self::encode_segment(chat_id),
            Self::encode_segment(&reaction_event),
            txn
        );
        self.send_result(
            self.request(
                reqwest::Method::PUT,
                &path,
                Some(&json!({"reason": "reaction removed"})),
                Duration::from_secs(15),
            )
            .await,
        )
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        let txn = self.next_txn();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/redact/{}/{}",
            Self::encode_segment(chat_id),
            Self::encode_segment(message_id),
            txn
        );
        self.request(
            reqwest::Method::PUT,
            &path,
            Some(&json!({})),
            Duration::from_secs(15),
        )
        .await
        .is_ok()
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let user_id = self.user_id().unwrap_or_default();
        if user_id.is_empty() {
            return Ok(());
        }
        let path = format!(
            "/_matrix/client/v3/rooms/{}/typing/{}",
            Self::encode_segment(chat_id),
            Self::encode_segment(&user_id)
        );
        self.request(
            reqwest::Method::PUT,
            &path,
            Some(&json!({"typing": true, "timeout": 30000})),
            Duration::from_secs(10),
        )
        .await
        .map(|_| ())
        .map_err(anyhow::Error::new)
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, reply_to, metadata)
            .await
    }

    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        MatrixPlatform::send_multiple_images(self, chat_id, images, metadata).await
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        if !self.config.reactions {
            return;
        }
        let (Some(message_id), room_id) =
            (event.message_id.as_deref(), event.source.chat_id.as_str())
        else {
            return;
        };
        let result = self.react(room_id, message_id, "👀").await;
        if result.success
            && let Some(reaction_event) = result.message_id
        {
            self.pending_reactions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((room_id.to_owned(), message_id.to_owned()), reaction_event);
        }
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        if !self.config.reactions {
            return;
        }
        let (Some(message_id), room_id) =
            (event.message_id.as_deref(), event.source.chat_id.as_str())
        else {
            return;
        };
        let eyes = self
            .pending_reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(room_id.to_owned(), message_id.to_owned()));
        if let Some(eyes) = eyes {
            let txn = self.next_txn();
            let path = format!(
                "/_matrix/client/v3/rooms/{}/redact/{}/{}",
                Self::encode_segment(room_id),
                Self::encode_segment(&eyes),
                txn
            );
            let _ = self
                .request(
                    reqwest::Method::PUT,
                    &path,
                    Some(&json!({"reason": "processing complete"})),
                    Duration::from_secs(10),
                )
                .await;
        }
        let emoji = if success { "✅" } else { "❌" };
        let _ = self.react(room_id, message_id, emoji).await;
    }
}

/// Registry entry: enabled with `MATRIX_HOMESERVER` and an access token or password login.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "matrix",
        "Matrix",
        PlatformSource::Builtin,
        &["MATRIX_HOMESERVER", "MATRIX_ACCESS_TOKEN"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = MatrixConfig::from_extra(&config.extra, &env);
            if parsed.homeserver.is_empty() {
                eprintln!("[matrix] homeserver is required");
                return None;
            }
            if !parsed.authenticated() {
                eprintln!("[matrix] an access_token or user_id + password is required");
                return None;
            }
            match MatrixPlatform::new(parsed) {
                Ok(mut platform) => {
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    let allow_private = config
                        .extra
                        .get("allow_private_urls")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    platform = platform.with_allow_private_urls(allow_private);
                    platform = platform.with_extra(config.extra.clone());
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[matrix] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_matrix)
}

#[cfg(test)]
mod tests;
