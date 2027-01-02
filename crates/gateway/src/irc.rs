//! IRC adapter, ported from upstream `plugins/platforms/irc/adapter.py`.
//!
//! Plain TCP or TLS (`tokio-rustls`) IRC client: `PASS`/`NICK`/`USER` registration with nick
//! collision retries, optional NickServ IDENTIFY, channel joins, `PING`/`PONG`, CTCP ACTION
//! normalization, channel mention gating, `allowed_users` filtering, markdown stripping and
//! UTF-8-byte-aware `PRIVMSG` chunking. No external IRC crate is used, matching upstream's
//! stdlib-only implementation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;
use rustls::pki_types::ServerName;
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf, split,
};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const MAX_MESSAGE_LENGTH: usize = 450;
pub const DEFAULT_PORT: u16 = 6697;
pub const DEFAULT_NICKNAME: &str = "hermes-bot";
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 30_000;
const MAX_PROTOCOL_LINE_BYTES: usize = 510;

/// Authorization env names declared by upstream `irc/adapter.py` registration.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("IRC_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("IRC_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type BoxedStream = Box<dyn Stream>;

#[derive(Debug, Clone)]
pub struct IrcConfig {
    pub server: String,
    pub port: u16,
    pub nickname: String,
    /// One channel or a comma-separated channel list (`#a,#b`).
    pub channel: String,
    pub use_tls: bool,
    pub server_password: String,
    pub nickserv_password: String,
    /// Legacy adapter-side nick allowlist (case-insensitive); empty allows all through to the
    /// gateway router's authz/pairing layer.
    pub allowed_users: Vec<String>,
    pub max_message_length: usize,
    pub connect_timeout_ms: u64,
    /// Automatic reconnect loop after an unexpected disconnect (default true).
    pub auto_reconnect: bool,
    pub reconnect_initial_ms: u64,
    pub reconnect_max_ms: u64,
    /// Flood-protection delay between multi-chunk sends (default 300ms, upstream parity).
    pub send_delay_ms: u64,
    /// Settle delay between NickServ IDENTIFY and JOIN (default 0ms; upstream sleeps 2s).
    pub nickserv_settle_ms: u64,
}

impl Default for IrcConfig {
    fn default() -> Self {
        Self {
            server: String::new(),
            port: DEFAULT_PORT,
            nickname: DEFAULT_NICKNAME.to_owned(),
            channel: String::new(),
            use_tls: true,
            server_password: String::new(),
            nickserv_password: String::new(),
            allowed_users: Vec::new(),
            max_message_length: MAX_MESSAGE_LENGTH,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            auto_reconnect: true,
            reconnect_initial_ms: 500,
            reconnect_max_ms: 30_000,
            send_delay_ms: 300,
            nickserv_settle_ms: 0,
        }
    }
}

fn extra_text(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    env(env_name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            extra
                .get(key)
                .and_then(|value| match value {
                    Value::String(text) => Some(text.trim().to_owned()),
                    Value::Number(number) => Some(number.to_string()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .filter(|value| !value.is_empty())
        })
}

fn parse_flag(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match env(env_name).filter(|value| !value.trim().is_empty()) {
        Some(text) => parse_flag(&text, default),
        None => match extra.get(key) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => parse_flag(text, default),
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => default,
        },
    }
}

fn extra_allow_set(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let raw = match extra.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(","),
        _ => env(env_name).unwrap_or_default(),
    };
    crate::authz::allow_set(&raw)
}

impl IrcConfig {
    pub fn new(server: impl Into<String>, channel: impl Into<String>) -> Self {
        Self {
            server: server.into().trim().to_owned(),
            channel: channel.into().trim().to_owned(),
            ..Self::default()
        }
    }

    /// Parse `platforms.irc` extra with `IRC_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let port = extra_text(extra, "port", "IRC_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let max_message_length =
            extra_text(extra, "max_message_length", "IRC_MAX_MESSAGE_LENGTH", env)
                .and_then(|raw| raw.parse::<usize>().ok())
                .map_or(defaults.max_message_length, |value| {
                    value.clamp(1, MAX_MESSAGE_LENGTH)
                });
        let connect_timeout_ms =
            extra_text(extra, "connect_timeout_ms", "IRC_CONNECT_TIMEOUT_MS", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.connect_timeout_ms)
                .max(1);
        let numeric = |key: &str, env_name: &str, default: u64| {
            extra_text(extra, key, env_name, env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(default)
        };
        let reconnect_initial_ms = numeric(
            "reconnect_initial_ms",
            "IRC_RECONNECT_INITIAL_MS",
            defaults.reconnect_initial_ms,
        )
        .max(1);
        let reconnect_max_ms = numeric(
            "reconnect_max_ms",
            "IRC_RECONNECT_MAX_MS",
            defaults.reconnect_max_ms,
        )
        .max(reconnect_initial_ms);
        let send_delay_ms = numeric("send_delay_ms", "IRC_SEND_DELAY_MS", defaults.send_delay_ms);
        let nickserv_settle_ms = numeric(
            "nickserv_settle_ms",
            "IRC_NICKSERV_SETTLE_MS",
            defaults.nickserv_settle_ms,
        );
        Self {
            server: extra_text(extra, "server", "IRC_SERVER", env).unwrap_or_default(),
            port,
            nickname: extra_text(extra, "nickname", "IRC_NICKNAME", env)
                .unwrap_or_else(|| defaults.nickname.clone()),
            channel: extra_text(extra, "channel", "IRC_CHANNEL", env).unwrap_or_default(),
            use_tls: extra_bool(extra, "use_tls", "IRC_USE_TLS", defaults.use_tls, env),
            server_password: extra_text(extra, "server_password", "IRC_SERVER_PASSWORD", env)
                .unwrap_or_default(),
            nickserv_password: extra_text(extra, "nickserv_password", "IRC_NICKSERV_PASSWORD", env)
                .unwrap_or_default(),
            allowed_users: extra_allow_set(extra, "allowed_users", "IRC_ALLOWED_USERS", env),
            max_message_length,
            connect_timeout_ms,
            auto_reconnect: extra_bool(
                extra,
                "auto_reconnect",
                "IRC_AUTO_RECONNECT",
                defaults.auto_reconnect,
                env,
            ),
            reconnect_initial_ms,
            reconnect_max_ms,
            send_delay_ms,
            nickserv_settle_ms,
        }
    }

    pub fn configured(&self) -> bool {
        !self.server.trim().is_empty() && !self.channel.trim().is_empty()
    }
}

/// Parsed IRC protocol line (`upstream _parse_irc_message`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IrcMessage {
    pub prefix: String,
    pub command: String,
    pub params: Vec<String>,
}

/// Parse a raw IRC line into prefix, command and params (trailing after ` :`).
pub fn parse_irc_message(raw: &str) -> IrcMessage {
    let mut rest = raw;
    let mut prefix = String::new();
    if let Some(stripped) = rest.strip_prefix(':') {
        match stripped.split_once(' ') {
            Some((head, tail)) => {
                prefix = head.to_owned();
                rest = tail;
            }
            None => {
                prefix = stripped.to_owned();
                rest = "";
            }
        }
    }
    let mut trailing = None;
    if let Some(index) = rest.find(" :") {
        trailing = Some(rest[index + 2..].to_owned());
        rest = &rest[..index];
    }
    let mut parts = rest.split_whitespace();
    let command = parts.next().unwrap_or_default().to_owned();
    let mut params: Vec<String> = parts.map(str::to_owned).collect();
    if let Some(trailing) = trailing {
        params.push(trailing);
    }
    IrcMessage {
        prefix,
        command,
        params,
    }
}

/// Extract nickname from an IRC prefix (`nick!user@host`).
pub fn extract_nick(prefix: &str) -> &str {
    prefix.split('!').next().unwrap_or(prefix)
}

fn now_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
        .to_string()
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

fn strip_protocol_control(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('\0', "")
}

fn tls_connector() -> Result<TlsConnector> {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let provider = rustls::crypto::ring::default_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn write_protocol_line<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    let clean = strip_protocol_control(line);
    let bytes = format!("{clean}\r\n");
    writer.write_all(bytes.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// Payload bytes available in a 510-byte line after `PRIVMSG <target> :` and CRLF.
pub fn privmsg_budget(target: &str) -> usize {
    let overhead = format!("PRIVMSG {target} :").len();
    MAX_PROTOCOL_LINE_BYTES.saturating_sub(overhead + 2)
}

/// Split one paragraph into UTF-8 chunks of at most `limit` bytes, preferring space boundaries.
pub fn chunk_paragraph(paragraph: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let mut chunks = Vec::new();
    let mut rest = paragraph;
    while !rest.is_empty() {
        if rest.len() <= limit {
            chunks.push(rest.to_owned());
            break;
        }
        // Largest character prefix that fits within `limit` bytes.
        let mut fit = 0usize;
        for (index, character) in rest.char_indices() {
            let next = index + character.len_utf8();
            if next > limit {
                break;
            }
            fit = next;
        }
        if fit == 0 {
            fit = rest.chars().next().map_or(1, char::len_utf8);
        }
        let mut split_at = fit;
        if let Some(space) = rest[..split_at].rfind(' ')
            && space > split_at / 3
        {
            split_at = space;
        }
        if split_at == 0 {
            split_at = fit;
        }
        chunks.push(rest[..split_at].trim_end().to_owned());
        rest = rest[split_at..].trim_start();
    }
    chunks
}

/// Upstream `_split_lines`: chunk every non-empty paragraph at `limit` bytes.
pub fn split_lines(paragraphs: &[String], limit: usize) -> Vec<String> {
    paragraphs
        .iter()
        .flat_map(|paragraph| chunk_paragraph(paragraph, limit))
        .collect()
}

/// Convert basic Markdown to IRC plain text (`upstream _strip_markdown`).
fn strip_markdown(text: &str) -> String {
    static BOLD_STAR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*").unwrap());
    static BOLD_UNDER: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"__(.+?)__").unwrap());
    static ITALIC_STAR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\*(.+?)\*").unwrap());
    static ITALIC_UNDER: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(^|[^A-Za-z0-9])_([^_]+)_([^A-Za-z0-9]|$)").unwrap()
    });
    static INLINE_CODE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"`(.+?)`").unwrap());
    static FENCE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"```[A-Za-z0-9_]*\n?").unwrap());
    static IMAGE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").unwrap());
    static LINK: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap());
    let mut output = text.to_owned();
    output = BOLD_STAR.replace_all(&output, "$1").into_owned();
    output = BOLD_UNDER.replace_all(&output, "$1").into_owned();
    output = ITALIC_STAR.replace_all(&output, "$1").into_owned();
    output = ITALIC_UNDER
        .replace_all(&output, "${1}${2}${3}")
        .into_owned();
    output = INLINE_CODE.replace_all(&output, "$1").into_owned();
    output = FENCE.replace_all(&output, "").into_owned();
    output = IMAGE.replace_all(&output, "$2").into_owned();
    output = LINK.replace_all(&output, "$1 ($2)").into_owned();
    output
}

fn split_message(content: &str, target: &str, max_message_length: usize) -> Vec<String> {
    let limit = max_message_length.min(privmsg_budget(target)).max(1);
    let plain = strip_markdown(content);
    let paragraphs: Vec<String> = plain
        .split('\n')
        .map(|paragraph| paragraph.replace('\r', " ").replace('\0', ""))
        .filter(|paragraph| !paragraph.trim().is_empty())
        .collect();
    let chunks = split_lines(&paragraphs, limit);
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}

struct Inner {
    config: IrcConfig,
    platform_config: PlatformConfig,
    writer: AsyncMutex<Option<WriteHalf<BoxedStream>>>,
    current_nick: Mutex<String>,
    connected: Mutex<bool>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
}

pub struct IrcPlatform {
    inner: Arc<Inner>,
    reader: Mutex<Option<BufReader<ReadHalf<BoxedStream>>>>,
    stop: Mutex<Option<CancellationToken>>,
}

impl IrcPlatform {
    pub fn new(config: IrcConfig) -> Result<Self> {
        let config = IrcConfig {
            server: config.server.trim().to_owned(),
            nickname: if config.nickname.trim().is_empty() {
                DEFAULT_NICKNAME.to_owned()
            } else {
                config.nickname.trim().to_owned()
            },
            channel: config.channel.trim().to_owned(),
            ..config
        };
        if !config.configured() {
            bail!("IRC requires server and channel");
        }
        Ok(Self {
            inner: Arc::new(Inner {
                current_nick: Mutex::new(config.nickname.clone()),
                config,
                platform_config: PlatformConfig::default(),
                writer: AsyncMutex::new(None),
                connected: Mutex::new(false),
                fatal_error: Mutex::default(),
            }),
            reader: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    fn inner_mut(&mut self) -> &mut Inner {
        Arc::get_mut(&mut self.inner).expect("adapter is not shared during configuration")
    }

    #[must_use]
    pub fn with_platform_config(mut self, config: PlatformConfig) -> Self {
        self.inner_mut().platform_config = config;
        self
    }

    pub fn config(&self) -> &IrcConfig {
        &self.inner.config
    }

    pub fn platform_config(&self) -> &PlatformConfig {
        &self.inner.platform_config
    }

    pub fn is_connected(&self) -> bool {
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) -> bool {
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), message.into(), retryable));
        false
    }

    fn current_nick(&self) -> String {
        self.inner
            .current_nick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_current_nick(&self, nick: &str) {
        if !nick.trim().is_empty() {
            *self
                .inner
                .current_nick
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = nick.trim().to_owned();
        }
    }

    async fn send_raw(&self, line: &str) -> std::result::Result<(), String> {
        let mut guard = self.inner.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err("Not connected".to_owned());
        };
        write_protocol_line(writer, line)
            .await
            .map_err(|error| format!("IRC write failed: {error}"))
    }

    fn collision_nick(&self) -> String {
        let base = self.inner.config.nickname.as_str();
        let current = self.current_nick();
        if let Some((_, suffix)) = current.rsplit_once('_')
            && !suffix.is_empty()
            && suffix.chars().all(|character| character.is_ascii_digit())
            && let Ok(number) = suffix.parse::<u32>()
        {
            let stem =
                base.trim_end_matches(['_', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9']);
            let stem = if stem.is_empty() { base } else { stem };
            return format!("{stem}_{}", number + 1);
        }
        if current == base {
            format!("{base}_")
        } else {
            format!("{base}_1")
        }
    }

    async fn register(
        &self,
        reader: &mut BufReader<ReadHalf<BoxedStream>>,
        writer: &mut WriteHalf<BoxedStream>,
    ) -> std::result::Result<(), (String, String, bool)> {
        if !self.inner.config.server_password.is_empty() {
            write_protocol_line(
                writer,
                &format!("PASS {}", self.inner.config.server_password),
            )
            .await
            .map_err(|error| {
                (
                    "connect_failed".to_owned(),
                    format!("IRC PASS failed: {error}"),
                    true,
                )
            })?;
        }
        write_protocol_line(writer, &format!("NICK {}", self.current_nick()))
            .await
            .map_err(|error| {
                (
                    "connect_failed".to_owned(),
                    format!("IRC NICK failed: {error}"),
                    true,
                )
            })?;
        write_protocol_line(
            writer,
            &format!(
                "USER {} 0 * :Hermes Agent",
                self.inner.config.nickname.replace(' ', "_")
            ),
        )
        .await
        .map_err(|error| {
            (
                "connect_failed".to_owned(),
                format!("IRC USER failed: {error}"),
                true,
            )
        })?;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(self.inner.config.connect_timeout_ms.max(1));
        let mut collisions = 0u32;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err((
                    "registration_timeout".to_owned(),
                    "IRC server did not send RPL_WELCOME".to_owned(),
                    true,
                ));
            }
            let mut line = String::new();
            let read = tokio::time::timeout(remaining, reader.read_line(&mut line)).await;
            let count = match read {
                Err(_) => {
                    return Err((
                        "registration_timeout".to_owned(),
                        "IRC server did not send RPL_WELCOME".to_owned(),
                        true,
                    ));
                }
                Ok(Err(error)) => {
                    return Err((
                        "connect_failed".to_owned(),
                        format!("IRC read failed: {error}"),
                        true,
                    ));
                }
                Ok(Ok(count)) => count,
            };
            if count == 0 {
                return Err((
                    "connect_failed".to_owned(),
                    "IRC server closed the connection during registration".to_owned(),
                    true,
                ));
            }
            let raw = line.trim_end_matches(['\r', '\n']);
            let message = parse_irc_message(raw);
            match message.command.as_str() {
                "PING" => {
                    let token = message.params.first().cloned().unwrap_or_default();
                    let _ = write_protocol_line(writer, &format!("PONG :{token}")).await;
                }
                "001" => {
                    if let Some(nick) = message.params.first()
                        && !nick.trim().is_empty()
                    {
                        self.set_current_nick(nick);
                    }
                    return Ok(());
                }
                "432" | "433" => {
                    collisions += 1;
                    if collisions > 10 {
                        return Err((
                            "nickname_in_use".to_owned(),
                            "IRC server rejected every nickname attempt".to_owned(),
                            false,
                        ));
                    }
                    let next = self.collision_nick();
                    self.set_current_nick(&next);
                    write_protocol_line(writer, &format!("NICK {next}"))
                        .await
                        .map_err(|error| {
                            (
                                "connect_failed".to_owned(),
                                format!("IRC NICK retry failed: {error}"),
                                true,
                            )
                        })?;
                }
                "464" | "465" => {
                    return Err((
                        "server_rejected".to_owned(),
                        format!("IRC server rejected the client ({})", message.command),
                        false,
                    ));
                }
                _ => {}
            }
        }
    }

    fn sender_allowed(&self, nick: &str) -> bool {
        let allowed = &self.inner.config.allowed_users;
        allowed.is_empty() || allowed.iter().any(|entry| entry.eq_ignore_ascii_case(nick))
    }

    /// Normalize one inbound `PRIVMSG` into a gateway event (channel mention gating, CTCP
    /// ACTION conversion, legacy `allowed_users`, self-filter).
    pub fn normalize_privmsg(
        &self,
        sender_nick: &str,
        target: &str,
        text: &str,
    ) -> Option<MessageEvent> {
        if sender_nick.is_empty() || target.is_empty() {
            return None;
        }
        let own_nick = self.current_nick();
        if sender_nick.eq_ignore_ascii_case(&own_nick) {
            return None;
        }
        let mut body = text.to_owned();
        if let Some(action) = body
            .strip_prefix("\x01ACTION ")
            .and_then(|rest| rest.strip_suffix('\x01'))
        {
            body = format!("* {sender_nick} {action}");
        } else if body.starts_with('\x01') {
            return None;
        }
        let is_channel = target.starts_with('#') || target.starts_with('&');
        if is_channel {
            let lower = body.to_ascii_lowercase();
            let mut addressed = false;
            for prefix in [
                format!("{}:", own_nick),
                format!("{},", own_nick),
                format!("{} ", own_nick),
            ] {
                let prefix_lower = prefix.to_ascii_lowercase();
                if lower.starts_with(&prefix_lower) {
                    body = body[prefix.len()..].trim().to_owned();
                    addressed = true;
                    break;
                }
            }
            if !addressed {
                return None;
            }
        }
        if !self.sender_allowed(sender_nick) {
            return None;
        }
        let mut source = SessionSource::new(
            PlatformId::new("irc"),
            if is_channel { target } else { sender_nick },
        );
        source.chat_name = Some(if is_channel {
            target.to_owned()
        } else {
            sender_nick.to_owned()
        });
        source.chat_type = if is_channel {
            ChatType::Group
        } else {
            ChatType::Dm
        };
        source.user_id = Some(sender_nick.to_owned());
        source.user_name = Some(sender_nick.to_owned());
        let message_id = uuid::Uuid::new_v4().to_string();
        source.message_id = Some(message_id.clone());
        Some(MessageEvent {
            text: body,
            message_type: MessageType::Text,
            source,
            message_id: Some(message_id),
            media: Vec::new(),
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp: Some(now_seconds()),
            admission_seq: None,
        })
    }

    async fn handle_line(&self, line: &str, inbound: &InboundSender) {
        let message = parse_irc_message(line);
        match message.command.as_str() {
            "PING" => {
                let token = message.params.first().cloned().unwrap_or_default();
                let _ = self.send_raw(&format!("PONG :{token}")).await;
            }
            "001" => {
                if let Some(nick) = message.params.first() {
                    self.set_current_nick(nick);
                }
            }
            "433" | "432" => {
                let next = self.collision_nick();
                self.set_current_nick(&next);
                let _ = self.send_raw(&format!("NICK {next}")).await;
            }
            "NICK" => {
                if let Some(nick) = message.params.first()
                    && extract_nick(&message.prefix).eq_ignore_ascii_case(&self.current_nick())
                {
                    self.set_current_nick(nick);
                }
            }
            "PRIVMSG" if message.params.len() >= 2 => {
                let sender = extract_nick(&message.prefix);
                let target = &message.params[0];
                let text = &message.params[1];
                if let Some(event) = self.normalize_privmsg(sender, target, text) {
                    let _ = inbound.send(event).await;
                }
            }
            _ => {}
        }
    }
}

#[async_trait]
impl Platform for IrcPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("irc")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: false,
            supports_media: false,
            supports_draft_streaming: false,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Bytes,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            return Ok(self.set_fatal(
                "config_missing",
                "IRC_SERVER and IRC_CHANNEL must be set",
                false,
            ));
        }
        let connect =
            TcpStream::connect((self.inner.config.server.as_str(), self.inner.config.port));
        let tcp = match tokio::time::timeout(
            Duration::from_millis(self.inner.config.connect_timeout_ms.max(1)),
            connect,
        )
        .await
        {
            Err(_) => {
                return Ok(self.set_fatal(
                    "connect_failed",
                    format!(
                        "IRC connect to {}:{} timed out",
                        self.inner.config.server, self.inner.config.port
                    ),
                    true,
                ));
            }
            Ok(Err(error)) => {
                return Ok(self.set_fatal(
                    "connect_failed",
                    format!(
                        "IRC connect to {}:{} failed: {error}",
                        self.inner.config.server, self.inner.config.port
                    ),
                    true,
                ));
            }
            Ok(Ok(stream)) => stream,
        };
        let stream: BoxedStream = if self.inner.config.use_tls {
            let connector = match tls_connector() {
                Ok(connector) => connector,
                Err(error) => {
                    return Ok(self.set_fatal("tls_init", error.to_string(), false));
                }
            };
            let server_name = match ServerName::try_from(self.inner.config.server.clone()) {
                Ok(name) => name,
                Err(error) => {
                    return Ok(self.set_fatal(
                        "connect_failed",
                        format!("invalid IRC server name: {error}"),
                        false,
                    ));
                }
            };
            match connector.connect(server_name, tcp).await {
                Ok(stream) => Box::new(stream),
                Err(error) => {
                    return Ok(self.set_fatal(
                        "connect_failed",
                        format!("IRC TLS handshake failed: {error}"),
                        true,
                    ));
                }
            }
        } else {
            Box::new(tcp)
        };
        let (read_half, mut write_half) = split(stream);
        let mut reader = BufReader::new(read_half);
        if let Err((code, message, retryable)) = self.register(&mut reader, &mut write_half).await {
            return Ok(self.set_fatal(&code, message, retryable));
        }
        if !self.inner.config.nickserv_password.is_empty() {
            let _ = write_protocol_line(
                &mut write_half,
                &format!(
                    "PRIVMSG NickServ :IDENTIFY {}",
                    self.inner.config.nickserv_password
                ),
            )
            .await;
            if self.inner.config.nickserv_settle_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.inner.config.nickserv_settle_ms))
                    .await;
            }
        }
        let channels: Vec<&str> = self
            .inner
            .config
            .channel
            .split(',')
            .map(str::trim)
            .filter(|channel| !channel.is_empty())
            .collect();
        if !channels.is_empty()
            && let Err(error) =
                write_protocol_line(&mut write_half, &format!("JOIN {}", channels.join(","))).await
        {
            return Ok(self.set_fatal(
                "join_failed",
                format!("IRC JOIN {} failed: {error}", channels.join(",")),
                true,
            ));
        }
        *self.inner.writer.lock().await = Some(write_half);
        *self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reader);
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
        {
            let mut writer = self.inner.writer.lock().await;
            if let Some(writer) = writer.as_mut() {
                let _ = write_protocol_line(writer, "QUIT :Hermes Agent shutting down").await;
            }
            *writer = None;
        }
        let _ = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.set_current_nick(&self.inner.config.nickname);
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let initial = Duration::from_millis(self.inner.config.reconnect_initial_ms.max(1));
        let maximum = Duration::from_millis(self.inner.config.reconnect_max_ms.max(1));
        let mut backoff = initial;
        'outer: loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                break 'outer;
            }
            let reader = self
                .reader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let Some(mut reader) = reader else {
                if !self.inner.config.auto_reconnect {
                    bail!("IRC is not connected");
                }
                tokio::select! {
                    () = shutdown.cancelled() => break 'outer,
                    () = stop.cancelled() => break 'outer,
                    () = tokio::time::sleep(backoff) => {}
                }
                match self.connect().await {
                    Ok(true) => {
                        backoff = initial;
                    }
                    _ => {
                        backoff = (backoff * 2).min(maximum);
                    }
                }
                continue 'outer;
            };
            loop {
                let mut line = String::new();
                let read = tokio::select! {
                    () = shutdown.cancelled() => break 'outer,
                    () = stop.cancelled() => break 'outer,
                    result = reader.read_line(&mut line) => result,
                };
                match read {
                    Ok(0) => break,
                    Ok(_) => {
                        let raw = line.trim_end_matches(['\r', '\n']);
                        if !raw.is_empty() {
                            self.handle_line(raw, &inbound).await;
                        }
                    }
                    Err(error) => {
                        eprintln!("[irc] receive error: {error}");
                        break;
                    }
                }
            }
            *self
                .inner
                .connected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            *self.inner.writer.lock().await = None;
            if shutdown.is_cancelled() || stop.is_cancelled() {
                break 'outer;
            }
            if !self.inner.config.auto_reconnect {
                let _ = self.set_fatal(
                    "connection_lost",
                    "IRC connection closed unexpectedly",
                    true,
                );
                break 'outer;
            }
            eprintln!("[irc] connection lost; reconnecting in {backoff:?}");
            tokio::select! {
                () = shutdown.cancelled() => break 'outer,
                () = stop.cancelled() => break 'outer,
                () = tokio::time::sleep(backoff) => {}
            }
            match self.connect().await {
                Ok(true) => {
                    backoff = initial;
                }
                Ok(false) => {
                    backoff = (backoff * 2).min(maximum);
                }
                Err(error) => {
                    eprintln!("[irc] reconnect failed: {error}");
                    backoff = (backoff * 2).min(maximum);
                }
            }
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let target = chat_id.trim();
        if target.is_empty()
            || target
                .chars()
                .any(|character| matches!(character, '\r' | '\n' | '\0' | ' '))
        {
            return SendResult::failed("invalid IRC target", SendErrorKind::BadFormat);
        }
        if content.trim().is_empty() {
            return SendResult::failed("empty message", SendErrorKind::BadFormat);
        }
        let lines = split_message(content, target, self.inner.config.max_message_length);
        if self.inner.writer.lock().await.is_none() {
            return SendResult::failed("Not connected", SendErrorKind::Transient);
        }
        let total = lines.len();
        for (index, line) in lines.iter().enumerate() {
            let safe = strip_protocol_control(line);
            if let Err(error) = self.send_raw(&format!("PRIVMSG {target} :{safe}")).await {
                return SendResult::failed(
                    format!("IRC send failed: {error}"),
                    SendErrorKind::Transient,
                );
            }
            if index + 1 < total && self.inner.config.send_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.inner.config.send_delay_ms)).await;
            }
        }
        SendResult::ok(Some(now_millis()))
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let chat_type = if chat_id.starts_with('#') || chat_id.starts_with('&') {
            "group"
        } else {
            "dm"
        };
        serde_json::json!({"name": chat_id, "type": chat_type})
    }
}

/// Registry entry: enabled with `IRC_SERVER` + `IRC_CHANNEL` or a `platforms.irc` block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "irc",
        "IRC",
        PlatformSource::Builtin,
        &["IRC_SERVER", "IRC_CHANNEL"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = IrcConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[irc] server and channel are required");
                return None;
            }
            match IrcPlatform::new(parsed) {
                Ok(platform) => {
                    Some(Box::new(platform.with_platform_config(config.clone()))
                        as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[irc] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
