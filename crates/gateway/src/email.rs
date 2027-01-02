//! Email platform adapter, ported from upstream `plugins/platforms/email/adapter.py`.
//!
//! Polls an IMAP mailbox for unseen messages (headers first, authorization before fetching the
//! MIME body, RFC 2971 IMAP ID when advertised), authenticates the From domain from the topmost
//! `Authentication-Results` header (DMARC / aligned SPF / aligned DKIM, pinned to `authserv_id`),
//! extracts plain/HTML bodies and attachments (including rendered `message/rfc822` attached
//! messages) into the profile media cache, and replies over SMTP with threading headers,
//! charset-transcoded bodies (UTF-8 or GB18030), attachments validated against [`MediaPolicy`],
//! IPv4-only fallback and reconnect backoff/attention tracking. TLS modes are implicit TLS,
//! STARTTLS and plain (for loopback test servers).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, allow_set};
use crate::chunking::chunk_markdown_message_with;
use crate::codec::{base64_decode, base64_encode};
use crate::media::{self, MediaKind, MediaPolicy};
use crate::pairing::PairingStore;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const MAX_MESSAGE_LENGTH: usize = 50_000;
pub const DEFAULT_IMAP_PORT: u16 = 993;
pub const DEFAULT_SMTP_PORT: u16 = 587;
pub const DEFAULT_POLL_INTERVAL: u64 = 15;
pub const DEFAULT_RECONNECT_INITIAL_SECONDS: u64 = 30;
pub const DEFAULT_RECONNECT_MAX_SECONDS: u64 = 300;
pub const DEFAULT_RECONNECT_ATTENTION_AFTER_SECONDS: u64 = 7200;
const MAX_FROM_LEN: usize = 2048;
const MAX_PREAUTH_HEADER_BYTES: usize = 64 * 1024;
const MAX_IMAP_LINE_BYTES: usize = 1024 * 1024;
const ASCII_LOWER: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut index = 0;
    while index < 256 {
        table[index] = if index >= b'A' as usize && index <= b'Z' as usize {
            (index as u8) + 32
        } else {
            index as u8
        };
        index += 1;
    }
    table
};

fn ascii_lower(text: &str) -> String {
    text.bytes()
        .map(|byte| ASCII_LOWER[byte as usize] as char)
        .collect()
}

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("EMAIL_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("EMAIL_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailSecurity {
    Tls,
    StartTls,
    Plain,
}

impl MailSecurity {
    pub fn parse(raw: &str, default: Self) -> Self {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "tls" | "ssl" | "implicit" => Self::Tls,
            "starttls" => Self::StartTls,
            "plain" | "none" => Self::Plain,
            _ => default,
        }
    }
}

fn extra_text(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(value) = extra.get(key) {
        match value {
            Value::String(text) if !text.trim().is_empty() => return Some(text.trim().to_owned()),
            Value::Number(number) => return Some(number.to_string()),
            Value::Bool(flag) => return Some(flag.to_string()),
            _ => {}
        }
    }
    env(env_name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if let Some(value) = extra.get(key) {
        return match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => default,
            },
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => default,
        };
    }
    env(env_name).map_or(default, |text| parse_truthy(&text))
}

/// Outbound body/header charset policy (`platforms.email.outbound_charset` / `EMAIL_OUTBOUND_CHARSET`).
/// `Auto` keeps ASCII/UTF-8 mail byte-identical and transcodes CJK bodies to GB18030 when every
/// character is representable (covers gb2312/gbk mail clients); `Gb18030` forces the transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundCharset {
    Auto,
    Utf8,
    Gb18030,
}

impl OutboundCharset {
    pub fn parse(raw: &str, default: Self) -> Self {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "auto" => Self::Auto,
            "utf8" | "utf" => Self::Utf8,
            "gb18030" | "gbk" | "gb2312" => Self::Gb18030,
            _ => default,
        }
    }
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x20000..=0x2FA1F
                | 0x3000..=0x30FF
                | 0xAC00..=0xD7AF
        )
    })
}

/// Encode outbound body bytes for the chosen charset. Returns `(charset_label, bytes)`; a body
/// that cannot be represented in GB18030 falls back to UTF-8 instead of emitting `?` corruption.
fn encode_outbound_body(body: &str, charset: OutboundCharset) -> (&'static str, Vec<u8>) {
    let chosen = match charset {
        OutboundCharset::Utf8 => OutboundCharset::Utf8,
        OutboundCharset::Gb18030 => OutboundCharset::Gb18030,
        OutboundCharset::Auto => {
            if has_cjk(body) {
                OutboundCharset::Gb18030
            } else {
                OutboundCharset::Utf8
            }
        }
    };
    if chosen == OutboundCharset::Gb18030 {
        let (encoded, _, had_errors) = encoding_rs::GB18030.encode(body);
        if !had_errors {
            return ("gb18030", encoded.into_owned());
        }
    }
    ("utf-8", body.as_bytes().to_vec())
}

/// Encode a non-ASCII header value as an RFC 2047 B-encoded word in the outbound charset.
fn encode_header_with_charset(value: &str, charset: OutboundCharset) -> String {
    if value.is_ascii() {
        return clean_header(value);
    }
    let cleaned = clean_header(value);
    let (label, bytes) = encode_outbound_body(&cleaned, charset);
    format!("=?{label}?B?{}?=", base64_encode(&bytes))
}

#[derive(Debug, Clone)]
pub struct EmailConfig {
    pub address: String,
    pub password: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: MailSecurity,
    pub imap_tls_verify: bool,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: MailSecurity,
    pub smtp_tls_verify: bool,
    pub poll_interval_secs: u64,
    pub skip_attachments: bool,
    pub require_authenticated_sender: bool,
    pub authserv_id: String,
    pub max_message_length: usize,
    pub profile: Option<PathBuf>,
    pub outbound_charset: OutboundCharset,
    /// `platforms.email.unauthorized_dm_behavior` is `pair`/`decline`: unknown authenticated
    /// senders pass through to the router so it can answer with a pairing code instead of being
    /// dropped before an event exists.
    pub answers_unknown_senders: bool,
    pub reconnect_initial_secs: u64,
    pub reconnect_max_secs: u64,
    pub reconnect_attention_after_secs: u64,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            address: String::new(),
            password: String::new(),
            imap_host: String::new(),
            imap_port: DEFAULT_IMAP_PORT,
            imap_security: MailSecurity::Tls,
            imap_tls_verify: true,
            smtp_host: String::new(),
            smtp_port: DEFAULT_SMTP_PORT,
            smtp_security: MailSecurity::StartTls,
            smtp_tls_verify: true,
            poll_interval_secs: DEFAULT_POLL_INTERVAL,
            skip_attachments: false,
            require_authenticated_sender: true,
            authserv_id: String::new(),
            max_message_length: MAX_MESSAGE_LENGTH,
            profile: None,
            outbound_charset: OutboundCharset::Auto,
            answers_unknown_senders: false,
            reconnect_initial_secs: DEFAULT_RECONNECT_INITIAL_SECONDS,
            reconnect_max_secs: DEFAULT_RECONNECT_MAX_SECONDS,
            reconnect_attention_after_secs: DEFAULT_RECONNECT_ATTENTION_AFTER_SECONDS,
        }
    }
}

impl EmailConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let smtp_port = extra_text(extra, "smtp_port", "EMAIL_SMTP_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.smtp_port);
        let imap_port = extra_text(extra, "imap_port", "EMAIL_IMAP_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.imap_port);
        let smtp_default = if smtp_port == 465 {
            MailSecurity::Tls
        } else {
            MailSecurity::StartTls
        };
        let require_authenticated_sender = if extra.contains_key("require_authenticated_sender") {
            extra_bool(extra, "require_authenticated_sender", "", true, env)
        } else {
            !extra_bool(
                extra,
                "trust_from_header",
                "EMAIL_TRUST_FROM_HEADER",
                false,
                env,
            )
        };
        let profile = extra
            .get("profile_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let parse_secs = |key: &str, env_name: &str, default: u64| -> u64 {
            extra_text(extra, key, env_name, env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(default)
        };
        let answers_unknown_senders = extra
            .get("unauthorized_dm_behavior")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| env("EMAIL_UNAUTHORIZED_DM_BEHAVIOR"))
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "pair" | "decline"
                )
            });
        Self {
            address: extra_text(extra, "address", "EMAIL_ADDRESS", env).unwrap_or_default(),
            password: extra_text(extra, "password", "EMAIL_PASSWORD", env).unwrap_or_default(),
            imap_host: extra_text(extra, "imap_host", "EMAIL_IMAP_HOST", env).unwrap_or_default(),
            imap_port,
            imap_security: MailSecurity::parse(
                &extra_text(extra, "imap_security", "EMAIL_IMAP_SECURITY", env).unwrap_or_default(),
                defaults.imap_security,
            ),
            imap_tls_verify: extra_bool(
                extra,
                "imap_tls_verify",
                "EMAIL_IMAP_TLS_VERIFY",
                true,
                env,
            ),
            smtp_host: extra_text(extra, "smtp_host", "EMAIL_SMTP_HOST", env).unwrap_or_default(),
            smtp_port,
            smtp_security: MailSecurity::parse(
                &extra_text(extra, "smtp_security", "EMAIL_SMTP_SECURITY", env).unwrap_or_default(),
                smtp_default,
            ),
            smtp_tls_verify: extra_bool(
                extra,
                "smtp_tls_verify",
                "EMAIL_SMTP_TLS_VERIFY",
                true,
                env,
            ),
            poll_interval_secs: extra_text(extra, "poll_interval", "EMAIL_POLL_INTERVAL", env)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(defaults.poll_interval_secs)
                .max(1),
            skip_attachments: extra_bool(
                extra,
                "skip_attachments",
                "EMAIL_SKIP_ATTACHMENTS",
                false,
                env,
            ),
            require_authenticated_sender,
            authserv_id: extra_text(extra, "authserv_id", "EMAIL_AUTHSERV_ID", env)
                .unwrap_or_default()
                .to_ascii_lowercase(),
            max_message_length: extra_text(
                extra,
                "max_message_length",
                "EMAIL_MAX_MESSAGE_LENGTH",
                env,
            )
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.max_message_length)
            .max(1),
            profile,
            outbound_charset: OutboundCharset::parse(
                &extra_text(extra, "outbound_charset", "EMAIL_OUTBOUND_CHARSET", env)
                    .unwrap_or_default(),
                defaults.outbound_charset,
            ),
            answers_unknown_senders,
            reconnect_initial_secs: parse_secs(
                "reconnect_initial_secs",
                "EMAIL_RECONNECT_INITIAL_SECS",
                defaults.reconnect_initial_secs,
            )
            .max(1),
            reconnect_max_secs: parse_secs(
                "reconnect_max_secs",
                "EMAIL_RECONNECT_MAX_SECS",
                defaults.reconnect_max_secs,
            )
            .max(1),
            reconnect_attention_after_secs: parse_secs(
                "reconnect_attention_after_secs",
                "EMAIL_RECONNECT_ATTENTION_AFTER_SECS",
                defaults.reconnect_attention_after_secs,
            ),
        }
    }

    pub fn new(address: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            password: password.into(),
            ..Self::default()
        }
    }
}

// ── Stream / TLS transport ─────────────────────────────────────────────────

#[derive(Debug)]
struct NoVerifier {
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_connector(host: &str, verify: bool) -> Result<TlsConnector> {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let provider = rustls::crypto::ring::default_provider();
    let config = if verify {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .context("TLS protocol versions")?
            .with_root_certificates(roots)
            .with_no_client_auth()
    } else {
        if !matches!(host, "127.0.0.1" | "::1" | "localhost") {
            eprintln!("[Email] TLS verification disabled for non-loopback host {host}");
        }
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .context("TLS protocol versions")?
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(NoVerifier {
                provider: std::sync::Arc::new(rustls::crypto::ring::default_provider()),
            }))
            .with_no_client_auth()
    };
    Ok(TlsConnector::from(std::sync::Arc::new(config)))
}

enum Connection {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

struct LineStream {
    connection: Connection,
    buffer: Vec<u8>,
}

impl LineStream {
    async fn from_tcp(
        tcp: TcpStream,
        host: &str,
        security: MailSecurity,
        verify: bool,
    ) -> Result<Self> {
        let connection = if security == MailSecurity::Tls {
            let connector = tls_connector(host, verify)?;
            let name = ServerName::try_from(host.to_owned()).context("server name")?;
            Connection::Tls(Box::new(
                connector
                    .connect(name, tcp)
                    .await
                    .context("TLS handshake")?,
            ))
        } else {
            Connection::Plain(tcp)
        };
        Ok(Self {
            connection,
            buffer: Vec::new(),
        })
    }

    async fn connect(host: &str, port: u16, security: MailSecurity, verify: bool) -> Result<Self> {
        let tcp = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("connect to {host}:{port}"))?;
        Self::from_tcp(tcp, host, security, verify).await
    }

    /// IPv4-only connection path (`AF_INET` addresses only), used as the SMTP fallback when the
    /// default dual-stack connect times out on an unreachable IPv6 address. Does not mutate any
    /// process-global resolver settings.
    async fn connect_ipv4(
        host: &str,
        port: u16,
        security: MailSecurity,
        verify: bool,
    ) -> Result<Self> {
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .with_context(|| format!("resolve {host}:{port}"))?
            .filter(std::net::SocketAddr::is_ipv4)
            .collect();
        let mut last_error: Option<std::io::Error> = None;
        for addr in addrs {
            match TcpStream::connect(addr).await {
                Ok(tcp) => return Self::from_tcp(tcp, host, security, verify).await,
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) => Err(error).with_context(|| format!("IPv4 connect to {host}:{port}")),
            None => bail!("no IPv4 address found for {host}:{port}"),
        }
    }

    async fn upgrade_tls(mut self, host: &str, verify: bool) -> Result<Self> {
        let Connection::Plain(tcp) = self.connection else {
            bail!("connection is already TLS");
        };
        if !self.buffer.is_empty() {
            bail!("unexpected buffered bytes before TLS upgrade");
        }
        let connector = tls_connector(host, verify)?;
        let name = ServerName::try_from(host.to_owned()).context("server name")?;
        self.connection = Connection::Tls(Box::new(
            connector
                .connect(name, tcp)
                .await
                .context("TLS handshake")?,
        ));
        Ok(self)
    }

    async fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        match &mut self.connection {
            Connection::Plain(stream) => stream.write_all(bytes).await?,
            Connection::Tls(stream) => stream.write_all(bytes).await?,
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        match &mut self.connection {
            Connection::Plain(stream) => stream.flush().await?,
            Connection::Tls(stream) => stream.flush().await?,
        }
        Ok(())
    }

    async fn write_line(&mut self, line: &str) -> Result<()> {
        self.write_all(line.as_bytes()).await?;
        self.write_all(b"\r\n").await?;
        self.flush().await
    }

    async fn read_more(&mut self) -> Result<usize> {
        let mut temp = [0u8; 4096];
        let read = match &mut self.connection {
            Connection::Plain(stream) => stream.read(&mut temp).await?,
            Connection::Tls(stream) => stream.read(&mut temp).await?,
        };
        if read == 0 {
            bail!("connection closed");
        }
        self.buffer.extend_from_slice(&temp[..read]);
        if self.buffer.len() > MAX_IMAP_LINE_BYTES {
            bail!("response line too long");
        }
        Ok(read)
    }

    async fn read_line(&mut self) -> Result<String> {
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=index).collect();
                while line
                    .last()
                    .is_some_and(|byte| *byte == b'\n' || *byte == b'\r')
                {
                    line.pop();
                }
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            self.read_more().await?;
        }
    }

    async fn read_exact_bytes(&mut self, length: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(length);
        let take = length.min(self.buffer.len());
        out.extend(self.buffer.drain(..take));
        while out.len() < length {
            let mut temp = [0u8; 4096];
            let want = (length - out.len()).min(temp.len());
            let read = match &mut self.connection {
                Connection::Plain(stream) => stream.read(&mut temp[..want]).await?,
                Connection::Tls(stream) => stream.read(&mut temp[..want]).await?,
            };
            if read == 0 {
                bail!("connection closed inside literal");
            }
            out.extend_from_slice(&temp[..read]);
            if out.len() > MAX_PREAUTH_HEADER_BYTES.max(length) * 4 {
                bail!("literal too large");
            }
        }
        Ok(out)
    }
}

// ── Header / MIME parsing ──────────────────────────────────────────────────

fn split_headers_body(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
        return (&raw[..index], &raw[index + 4..]);
    }
    if let Some(index) = raw.windows(2).position(|window| window == b"\n\n") {
        return (&raw[..index], &raw[index + 2..]);
    }
    (raw, &[])
}

fn parse_headers(raw: &[u8]) -> BTreeMap<String, Vec<String>> {
    let text = String::from_utf8_lossy(raw);
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(key) = &last_key
                && let Some(values) = headers.get_mut(key)
                && let Some(last) = values.last_mut()
            {
                last.push(' ');
                last.push_str(line.trim());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        headers
            .entry(key_lower.clone())
            .or_default()
            .push(value.trim().to_owned());
        last_key = Some(key_lower);
    }
    headers
}

fn header_first<'a>(headers: &'a BTreeMap<String, Vec<String>>, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|values| values.first())
        .map_or("", String::as_str)
}

fn decode_charset(payload: &[u8], charset: &str, _errors_replace: bool) -> String {
    let label = charset
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase();
    match label.as_str() {
        "" | "unknown-8bit" | "unknown" | "x-unknown" | "default" | "us-ascii" | "ascii"
        | "utf8" | "utf-8" => {
            return String::from_utf8_lossy(payload).into_owned();
        }
        "iso-8859-1" | "latin-1" | "latin1" | "ansi_x3.110-1983" => {
            return payload.iter().map(|byte| *byte as char).collect();
        }
        _ => {}
    }
    let mapped = match label.as_str() {
        "gb2312" | "gbk" | "gb18030" | "gb_2312-80" | "x-gbk" => "gb18030",
        "ks_c_5601-1987" | "ksc5601" => "euc-kr",
        "cp-850" => "ibm850",
        other => other,
    };
    if let Some(encoding) = encoding_rs::Encoding::for_label(mapped.as_bytes()) {
        let (decoded, _) = encoding.decode_without_bom_handling(payload);
        return decoded.into_owned();
    }
    // Unknown or malformed labels degrade lossily to UTF-8, then latin-1 never fails.
    match std::str::from_utf8(payload) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(payload).into_owned(),
    }
}

fn decode_quoted_printable_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        match input[index] {
            b'=' if index + 2 < input.len()
                && input[index + 1] == b'\r'
                && input[index + 2] == b'\n' =>
            {
                index += 3;
            }
            b'=' if index + 1 < input.len() && input[index + 1] == b'\n' => {
                index += 2;
            }
            b'=' if index + 2 < input.len() => {
                let hex = |byte: u8| match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                };
                if let (Some(high), Some(low)) = (hex(input[index + 1]), hex(input[index + 2])) {
                    out.push((high << 4) | low);
                    index += 3;
                } else {
                    out.push(b'=');
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    out
}

fn decode_transfer_body(headers: &BTreeMap<String, Vec<String>>, body: &[u8]) -> Vec<u8> {
    let encoding = header_first(headers, "content-transfer-encoding").to_ascii_lowercase();
    match encoding.trim() {
        "base64" => base64_decode(&String::from_utf8_lossy(body)).unwrap_or_else(|_| body.to_vec()),
        "quoted-printable" => decode_quoted_printable_bytes(body),
        _ => body.to_vec(),
    }
}

/// Decode RFC 2047 encoded words in a header value; malformed input degrades lossily.
pub fn decode_header_value(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find("=?") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(q1) = after.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let charset = &after[..q1];
        let after = &after[q1 + 1..];
        let Some(q2) = after.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let encoding = &after[..q2];
        let after = &after[q2 + 1..];
        let Some(end) = after.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let data = &after[..end];
        let decoded = if encoding.eq_ignore_ascii_case("B") {
            base64_decode(data).unwrap_or_else(|_| data.as_bytes().to_vec())
        } else if encoding.eq_ignore_ascii_case("Q") {
            decode_quoted_printable_bytes(&data.replace('_', " ").into_bytes())
        } else {
            data.as_bytes().to_vec()
        };
        out.push_str(&decode_charset(&decoded, charset, true));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn strip_comments(text: &str) -> String {
    let mut current = text.to_owned();
    loop {
        let mut out = String::with_capacity(current.len());
        let mut depth = 0i32;
        let mut changed = false;
        for ch in current.chars() {
            match ch {
                '(' => {
                    depth += 1;
                    changed = true;
                    out.push(' ');
                }
                ')' if depth > 0 => depth -= 1,
                ')' => out.push(')'),
                other if depth == 0 => out.push(other),
                _ => {}
            }
        }
        if !changed {
            return current;
        }
        current = out;
    }
}

fn single_addr_spec(value: &str) -> Option<String> {
    let local_and_domain: Vec<&str> = value.split('@').collect();
    if local_and_domain.len() != 2 {
        return None;
    }
    let (local, domain) = (local_and_domain[0], local_and_domain[1]);
    if local.is_empty()
        || domain.is_empty()
        || local
            .chars()
            .any(|ch| ch.is_whitespace() || ",;:\"()\\<>[]".contains(ch))
        || domain
            .chars()
            .any(|ch| ch.is_whitespace() || ",;:\"()\\<>@[]".contains(ch))
    {
        return None;
    }
    Some(format!("{local}@{domain}"))
}

fn remove_quoted_segments(text: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in text.chars() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
                out.push(' ');
            }
        } else if ch == '"' {
            quoted = true;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extract exactly one bare ASCII-case-folded addr-spec from a `From:` value.
pub fn extract_email_address(raw: &str) -> String {
    let value = {
        let mut folded = String::new();
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' || ch == '\n' {
                let mut lookahead = chars.clone();
                if lookahead
                    .next()
                    .is_some_and(|next| next == ' ' || next == '\t')
                {
                    while chars
                        .peek()
                        .is_some_and(|next| *next == ' ' || *next == '\t')
                    {
                        chars.next();
                    }
                    folded.push(' ');
                    continue;
                }
            }
            folded.push(ch);
        }
        folded
    };
    if value.chars().count() > MAX_FROM_LEN || value.matches('(').count() > 64 {
        return String::new();
    }
    let mut bracket: Option<(String, String)> = None;
    {
        let mut quoted = false;
        let mut escaped = false;
        let mut start_q = 0usize;
        let mut start_b = 0usize;
        let mut in_bracket = false;
        let chars: Vec<(usize, char)> = value.char_indices().collect();
        for (index, ch) in chars {
            if escaped {
                escaped = false;
                continue;
            }
            if quoted {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quoted = false;
                }
                continue;
            }
            match ch {
                '"' => quoted = true,
                '<' => {
                    start_q = index;
                    start_b = index + ch.len_utf8();
                    in_bracket = true;
                }
                '>' if in_bracket => {
                    let display = value[..start_q].to_owned();
                    let addr = value[start_b..index].to_owned();
                    bracket = Some((display, addr));
                    in_bracket = false;
                }
                _ => {}
            }
        }
    }
    let addr = if let Some((display, bracketed)) = bracket {
        let Some(bracketed) = single_addr_spec(bracketed.trim()) else {
            return String::new();
        };
        // Quoted display names may contain arbitrary text (including angle brackets); remove
        // them before checking the unquoted display part for a second mailbox/group.
        let display = remove_quoted_segments(&display);
        let display = strip_comments(&display).trim().to_owned();
        if display.contains(';') || display.contains('"') || display.contains('\\') {
            return String::new();
        }
        if display.contains('@') && !display.eq_ignore_ascii_case(&bracketed) {
            return String::new();
        }
        bracketed
    } else {
        let stripped = strip_comments(&value);
        let stripped = stripped.trim().trim_matches('"');
        if stripped.contains(',')
            || stripped.contains(';')
            || stripped.contains('<')
            || stripped.contains('>')
        {
            return String::new();
        }
        let Some(spec) = single_addr_spec(stripped) else {
            return String::new();
        };
        spec
    };
    ascii_lower(&addr)
}

fn is_automated_sender(address: &str, headers: &BTreeMap<String, Vec<String>>) -> bool {
    const PATTERNS: [&str; 12] = [
        "noreply",
        "no-reply",
        "no_reply",
        "donotreply",
        "do-not-reply",
        "mailer-daemon",
        "postmaster",
        "bounce",
        "notifications@",
        "automated@",
        "auto-confirm",
        "auto-reply",
    ];
    let lower = address.to_ascii_lowercase();
    if PATTERNS.iter().any(|pattern| lower.contains(pattern)) || lower.contains("automailer") {
        return true;
    }
    if let Some(value) = headers.get("auto-submitted").and_then(|v| v.first())
        && !value.eq_ignore_ascii_case("no")
    {
        return true;
    }
    if let Some(value) = headers.get("precedence").and_then(|v| v.first()) {
        let lower = value.to_ascii_lowercase();
        if matches!(lower.trim(), "bulk" | "list" | "junk") {
            return true;
        }
    }
    for header in ["x-auto-response-suppress", "list-unsubscribe"] {
        if headers
            .get(header)
            .and_then(|v| v.first())
            .is_some_and(|value| !value.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn strip_html(html: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' => {
                in_tag = false;
                let lower = tag.trim().to_ascii_lowercase();
                let name = lower.split_whitespace().next().unwrap_or("");
                if name == "br" || name.starts_with("br/") || name == "p" || name == "/p" {
                    text.push('\n');
                }
            }
            _ if in_tag => tag.push(ch),
            _ => text.push(ch),
        }
    }
    let text = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let mut collapsed = String::new();
    let mut blank_run = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            if !collapsed.is_empty() && !collapsed.ends_with('\n') {
                collapsed.push('\n');
            }
            collapsed.push_str(trimmed);
            collapsed.push('\n');
        }
    }
    collapsed.trim().to_owned()
}

fn split_header_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if quoted {
            if ch == '\\' {
                escaped = true;
                current.push(ch);
            } else {
                if ch == '"' {
                    quoted = false;
                }
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' => {
                quoted = true;
                current.push(ch);
            }
            ';' => {
                tokens.push(current.trim().to_owned());
                current.clear();
            }
            other => current.push(other),
        }
    }
    if !current.trim().is_empty() {
        tokens.push(current.trim().to_owned());
    }
    tokens
}

fn unquote_param(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn decode_rfc2231_value(raw: &str, encoded: bool) -> String {
    if !encoded {
        return decode_header_value(raw);
    }
    let mut pieces = raw.splitn(3, '\'');
    let first = pieces.next().unwrap_or("");
    let second = pieces.next();
    let rest = pieces.next();
    let (charset, data) = match (first, second, rest) {
        (charset, Some(_language), Some(rest)) => (charset, rest),
        _ => ("utf-8", raw),
    };
    let bytes = percent_decode_bytes(data);
    decode_charset(&bytes, charset, true)
}

/// Parse `type/subtype; key=value; key*=charset''value; key*0*=...` parameters, decoding
/// RFC 2231 continuations and percent-encoded values.
fn parse_parameters(value: &str) -> (String, BTreeMap<String, String>) {
    let tokens = split_header_tokens(value);
    let mime = tokens
        .first()
        .map(|head| head.to_ascii_lowercase())
        .unwrap_or_default();
    let mut plain: BTreeMap<String, String> = BTreeMap::new();
    let mut continuations: BTreeMap<String, BTreeMap<usize, (String, bool)>> = BTreeMap::new();
    let mut single_encoded: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for token in tokens.iter().skip(1) {
        let Some((key, raw_value)) = token.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let value = unquote_param(raw_value);
        if let Some((base, section, encoded)) = parse_rfc2231_key(&key) {
            match section {
                Some(index) => {
                    continuations
                        .entry(base)
                        .or_default()
                        .insert(index, (value, encoded));
                }
                None => {
                    single_encoded.insert(base, (value, encoded));
                }
            }
        } else {
            plain.insert(key, value);
        }
    }
    for (base, encoded) in single_encoded {
        plain.insert(base, decode_rfc2231_value(&encoded.0, encoded.1));
    }
    for (base, sections) in continuations {
        let mut joined = String::new();
        let mut any_encoded = false;
        for (_, (value, encoded)) in sections {
            if encoded {
                any_encoded = true;
            }
            joined.push_str(&value);
        }
        plain.insert(base, decode_rfc2231_value(&joined, any_encoded));
    }
    (mime, plain)
}

fn parse_rfc2231_key(key: &str) -> Option<(String, Option<usize>, bool)> {
    let (base, rest) = key.split_once('*')?;
    if base.is_empty() {
        return None;
    }
    if rest.is_empty() {
        return Some((base.to_owned(), None, true));
    }
    let (number, encoded) = if let Some(number) = rest.strip_suffix('*') {
        (number, true)
    } else {
        (rest, false)
    };
    if number.is_empty() || !number.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let index = number.parse::<usize>().ok()?;
    Some((base.to_owned(), Some(index), encoded))
}

fn parse_content_type(value: &str) -> (String, BTreeMap<String, String>) {
    parse_parameters(value)
}

fn valid_header_params(
    headers: &BTreeMap<String, Vec<String>>,
    name: &str,
) -> BTreeMap<String, String> {
    let (_, params) = parse_parameters(header_first(headers, name));
    params
}

fn boundary_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let mut parts = Vec::new();
    let mut part_start: Option<usize> = None;
    let mut pos = 0usize;
    while pos < body.len() {
        let line_end = body[pos..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| pos + offset + 1)
            .unwrap_or(body.len());
        let mut line = &body[pos..line_end];
        if line.ends_with(b"\n") {
            line = &line[..line.len() - 1];
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.starts_with(marker_bytes) {
            let rest = &line[marker_bytes.len()..];
            let rest_trimmed = String::from_utf8_lossy(rest);
            let rest_trimmed = rest_trimmed.trim();
            if rest_trimmed.is_empty() || rest_trimmed == "--" || rest_trimmed.starts_with("--") {
                if let Some(start) = part_start.take() {
                    let mut end = pos;
                    if end >= start + 2 && &body[end - 2..end] == b"\r\n" {
                        end -= 2;
                    } else if end > start && body[end - 1] == b'\n' {
                        end -= 1;
                    }
                    parts.push(&body[start..end]);
                }
                if rest_trimmed.starts_with("--") {
                    break;
                }
                part_start = Some(line_end);
                pos = line_end;
                continue;
            }
        }
        pos = line_end;
    }
    if let Some(start) = part_start
        && start <= body.len()
    {
        let mut end = body.len();
        if end >= start + 2 && &body[end - 2..end] == b"\r\n" {
            end -= 2;
        }
        parts.push(&body[start..end]);
    }
    parts
}

fn is_attached_message_mime(mime: &str) -> bool {
    matches!(mime, "message/rfc822" | "message/global")
}

fn is_attachment_part(headers: &BTreeMap<String, Vec<String>>, mime: &str) -> bool {
    let disposition = header_first(headers, "content-disposition").to_ascii_lowercase();
    let is_inline_text = mime == "text/plain" || mime == "text/html";
    is_attached_message_mime(mime)
        || disposition.contains("attachment")
        || (disposition.contains("inline") && !is_inline_text)
}

fn collect_text_parts(
    headers: &BTreeMap<String, Vec<String>>,
    body: &[u8],
    depth: usize,
    budget: &mut usize,
    plain: &mut Option<String>,
    html: &mut Option<String>,
) {
    if depth > 16 || *budget == 0 {
        return;
    }
    *budget = budget.saturating_sub(1);
    let content_type = header_first(headers, "content-type");
    let (mime, params) = parse_content_type(content_type);
    if mime.starts_with("multipart/") {
        let Some(boundary) = params.get("boundary") else {
            return;
        };
        if header_first(headers, "content-disposition")
            .to_ascii_lowercase()
            .contains("attachment")
        {
            return;
        }
        for part in boundary_parts(body, boundary) {
            let (part_headers_raw, part_body) = split_headers_body(part);
            let part_headers = parse_headers(part_headers_raw);
            let (part_mime, _) = parse_content_type(header_first(&part_headers, "content-type"));
            if part_mime.starts_with("multipart/") {
                collect_text_parts(&part_headers, part_body, depth + 1, budget, plain, html);
                continue;
            }
            if is_attachment_part(&part_headers, &part_mime) {
                continue;
            }
            collect_text_parts(&part_headers, part_body, depth + 1, budget, plain, html);
        }
        return;
    }
    if is_attachment_part(headers, &mime) {
        return;
    }
    let decoded = decode_transfer_body(headers, body);
    let decoded_text = decode_charset(
        &decoded,
        params.get("charset").map_or("utf-8", String::as_str),
        true,
    );
    match mime.as_str() {
        "text/plain" if plain.is_none() && !decoded_text.trim().is_empty() => {
            *plain = Some(decoded_text);
        }
        "text/html" if html.is_none() => *html = Some(decoded_text),
        "" if plain.is_none() => *plain = Some(decoded_text),
        _ => {}
    }
}

fn extract_text_from_entity(headers: &BTreeMap<String, Vec<String>>, body: &[u8]) -> String {
    let content_type = header_first(headers, "content-type");
    let (mime, params) = parse_content_type(content_type);
    if mime.starts_with("multipart/") {
        let mut plain = None;
        let mut html = None;
        let mut budget = 256usize;
        collect_text_parts(headers, body, 0, &mut budget, &mut plain, &mut html);
        if let Some(plain) = plain {
            return plain;
        }
        if let Some(html) = html {
            return strip_html(&html);
        }
        return String::new();
    }
    let decoded = decode_transfer_body(headers, body);
    let charset = params.get("charset").cloned().unwrap_or_default();
    let text = decode_charset(&decoded, &charset, true);
    if mime == "text/html" {
        strip_html(&text)
    } else {
        text
    }
}

#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    pub path: String,
    pub filename: String,
    pub kind: MessageType,
    pub media_type: String,
}

fn attachment_filename(headers: &BTreeMap<String, Vec<String>>) -> Option<String> {
    let disposition = valid_header_params(headers, "content-disposition");
    let content_type = valid_header_params(headers, "content-type");
    disposition
        .get("filename")
        .or_else(|| content_type.get("name"))
        .map(|name| decode_header_value(name).trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Cache root for extracted attachments: the explicit profile when one is configured, else the
/// active profile root (so profile-less EmailPlatform instances still cache instead of dropping).
fn attachment_cache_profile(profile: Option<&Path>) -> Option<PathBuf> {
    profile
        .map(Path::to_path_buf)
        .or_else(hermes_config::credentials::active_root)
}

fn attached_message_filename(subject: &str) -> String {
    let cleaned: String = subject
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = cleaned.chars().take(60).collect();
    let trimmed = trimmed.trim().trim_matches('.');
    if trimmed.is_empty() {
        "attached-message.txt".to_owned()
    } else {
        format!("{trimmed}.txt")
    }
}

/// Render an attached `message/rfc822` entity (headers + decoded text body) as a readable
/// document, then walk the nested message for its own attachments.
fn cache_attached_message(
    headers: &BTreeMap<String, Vec<String>>,
    body: &[u8],
    depth: usize,
    budget: &mut usize,
    skip: bool,
    profile: Option<&Path>,
    attachments: &mut Vec<ParsedAttachment>,
) {
    let payload = decode_transfer_body(headers, body);
    if payload.is_empty() {
        return;
    }
    let Some(profile) = attachment_cache_profile(profile) else {
        return;
    };
    let (nested_headers_raw, nested_body_raw) = split_headers_body(&payload);
    let nested_headers = parse_headers(nested_headers_raw);
    let nested_from = decode_header_value(header_first(&nested_headers, "from"));
    let nested_subject = decode_header_value(header_first(&nested_headers, "subject"));
    let nested_date = header_first(&nested_headers, "date").to_owned();
    let nested_body = extract_text_from_entity(&nested_headers, nested_body_raw);
    let rendered = format!(
        "[Attached message]\nFrom: {}\nSubject: {}\nDate: {}\n\n{}",
        clean_header(&nested_from),
        clean_header(&nested_subject),
        clean_header(&nested_date),
        nested_body
    );
    let filename =
        attachment_filename(headers).unwrap_or_else(|| attached_message_filename(&nested_subject));
    if let Ok(path) =
        media::cache_media_bytes(&profile, MediaKind::Document, ".txt", rendered.as_bytes())
    {
        attachments.push(ParsedAttachment {
            path: path.to_string_lossy().into_owned(),
            filename,
            kind: MessageType::Document,
            media_type: "message/rfc822".to_owned(),
        });
    }
    if !skip && depth < 16 && *budget > 0 {
        walk_attachments(
            &nested_headers,
            nested_body_raw,
            depth + 1,
            budget,
            skip,
            Some(&profile),
            attachments,
        );
    }
}

fn walk_attachments(
    headers: &BTreeMap<String, Vec<String>>,
    body: &[u8],
    depth: usize,
    budget: &mut usize,
    skip: bool,
    profile: Option<&Path>,
    attachments: &mut Vec<ParsedAttachment>,
) {
    if skip || depth > 16 || *budget == 0 {
        return;
    }
    *budget = budget.saturating_sub(1);
    let content_type = header_first(headers, "content-type");
    let (mime, params) = parse_content_type(content_type);
    if mime.starts_with("multipart/") {
        let Some(boundary) = params.get("boundary") else {
            return;
        };
        for part in boundary_parts(body, boundary) {
            let (part_headers_raw, part_body) = split_headers_body(part);
            let part_headers = parse_headers(part_headers_raw);
            walk_attachments(
                &part_headers,
                part_body,
                depth + 1,
                budget,
                skip,
                profile,
                attachments,
            );
        }
        return;
    }
    if !is_attachment_part(headers, &mime) {
        return;
    }
    if is_attached_message_mime(&mime) {
        cache_attached_message(headers, body, depth, budget, skip, profile, attachments);
        return;
    }
    let payload = decode_transfer_body(headers, body);
    if payload.is_empty() {
        return;
    }
    let filename = attachment_filename(headers)
        .unwrap_or_else(|| format!("attachment.{}", mime.rsplit('/').next().unwrap_or("bin")));
    let extension = Path::new(&filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_else(|| media::extension_for_mime(&mime, ".bin"));
    let image = matches!(
        extension.as_str(),
        ".jpg" | ".jpeg" | ".png" | ".gif" | ".webp"
    );
    let Some(profile) = attachment_cache_profile(profile) else {
        return;
    };
    let kind = if image {
        MediaKind::Image
    } else {
        MediaKind::Document
    };
    let Ok(path) = media::cache_media_bytes(&profile, kind, &extension, &payload) else {
        return;
    };
    attachments.push(ParsedAttachment {
        path: path.to_string_lossy().into_owned(),
        filename,
        kind: if image {
            MessageType::Photo
        } else {
            MessageType::Document
        },
        media_type: if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        },
    });
}

fn extract_attachments(
    headers: &BTreeMap<String, Vec<String>>,
    body: &[u8],
    skip: bool,
    profile: Option<&Path>,
) -> Vec<ParsedAttachment> {
    if skip {
        return Vec::new();
    }
    let content_type = header_first(headers, "content-type");
    let (mime, _) = parse_content_type(content_type);
    if !mime.starts_with("multipart/") {
        return Vec::new();
    }
    let mut attachments = Vec::new();
    let mut budget = 256usize;
    walk_attachments(
        headers,
        body,
        0,
        &mut budget,
        skip,
        profile,
        &mut attachments,
    );
    attachments
}

// ── Sender authentication ──────────────────────────────────────────────────

fn domain_of(address: &str) -> String {
    let domain = address
        .rsplit_once('@')
        .map_or(address, |(_, domain)| domain);
    ascii_lower(domain.trim())
}

fn domains_aligned(left: &str, right: &str) -> bool {
    let left = ascii_lower(left.trim()).trim_end_matches('.').to_owned();
    let right = ascii_lower(right.trim()).trim_end_matches('.').to_owned();
    !left.is_empty()
        && !right.is_empty()
        && (left == right
            || left.ends_with(&format!(".{right}"))
            || right.ends_with(&format!(".{left}")))
}

fn split_auth_clauses(text: &str) -> Option<Vec<String>> {
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && (quoted || depth > 0) {
            if quoted {
                current.push(ch);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if let Some(next) = chars.next() {
                let _ = next;
            }
            continue;
        }
        if quoted {
            if ch == '"' {
                quoted = false;
            }
            current.push(ch);
        } else if depth > 0 {
            match ch {
                '(' => {
                    depth += 1;
                    current.push(ch);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        current.push(' ');
                    }
                }
                _ => current.push(ch),
            }
        } else {
            match ch {
                '(' => {
                    depth = 1;
                    current.push(' ');
                }
                '"' => {
                    quoted = true;
                    current.push(ch);
                }
                ')' => return None,
                ';' => {
                    clauses.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            }
        }
    }
    if quoted || depth > 0 {
        return None;
    }
    clauses.push(current);
    Some(clauses)
}

fn auth_props(text: &str) -> Vec<(String, String)> {
    // Parse `property=value` tokens outside quoted strings; strip surrounding quotes from value.
    let mut props = Vec::new();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if quoted {
            if ch == '\\' {
                escaped = true;
                current.push(ch);
            } else {
                if ch == '"' {
                    quoted = false;
                }
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' => {
                quoted = true;
                current.push(ch);
            }
            ch if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    for token in tokens {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "header.from" | "header.d" | "smtp.mailfrom" | "smtp.from" | "envelope-from"
        ) {
            props.push((key, value.trim().trim_matches('"').to_owned()));
        }
    }
    props
}

pub fn verify_sender_authentication(
    headers: &BTreeMap<String, Vec<String>>,
    from_addr: &str,
    authserv_id: &str,
) -> (bool, String) {
    let from_domain = domain_of(from_addr);
    if from_domain.is_empty() {
        return (false, "missing From domain".to_owned());
    }
    let Some(raw) = headers
        .get("authentication-results")
        .and_then(|v| v.first())
    else {
        return (false, "no Authentication-Results header".to_owned());
    };
    let trusted: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(clauses) = split_auth_clauses(&trusted) else {
        return (
            false,
            "unbalanced quote or comment in Authentication-Results".to_owned(),
        );
    };
    if authserv_id.is_empty() {
        return (
            false,
            "authserv-id is not configured; refusing to trust Authentication-Results".to_owned(),
        );
    }
    if clauses
        .first()
        .is_none_or(|clause| clause.trim().to_ascii_lowercase() != authserv_id)
    {
        return (
            false,
            "no Authentication-Results from trusted authserv-id".to_owned(),
        );
    }
    let mut dmarc = Vec::new();
    let mut spf = Vec::new();
    let mut dkim = Vec::new();
    for clause in clauses.iter().skip(1) {
        let trimmed = clause.trim().trim_end_matches(';').trim_start();
        let Some((method, after)) = trimmed.split_once('=') else {
            continue;
        };
        let method = method.trim().to_ascii_lowercase();
        let mut parts = after.trim_start().splitn(2, |ch: char| ch.is_whitespace());
        let verdict = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let props = auth_props(parts.next().unwrap_or(""));
        let entry = (verdict, props);
        match method.as_str() {
            "dmarc" => dmarc.push(entry),
            "spf" => spf.push(entry),
            "dkim" => dkim.push(entry),
            _ => {}
        }
    }
    let aligned = |props: &[(String, String)], names: &[&str], required: bool| -> bool {
        let domains: Vec<String> = props
            .iter()
            .filter(|(key, _)| names.contains(&key.as_str()))
            .map(|(_, value)| domain_of(value))
            .collect();
        (!domains.is_empty() || !required)
            && domains
                .iter()
                .all(|domain| domains_aligned(domain, &from_domain))
    };
    if dmarc.len() > 1 {
        return (false, "ambiguous dmarc result".to_owned());
    }
    if dmarc
        .iter()
        .any(|(verdict, props)| verdict == "pass" && aligned(props, &["header.from"], false))
    {
        return (true, "dmarc=pass".to_owned());
    }
    if spf.len() == 1
        && spf[0].0 == "pass"
        && aligned(
            &spf[0].1,
            &["smtp.mailfrom", "smtp.from", "envelope-from"],
            true,
        )
    {
        return (true, "spf=pass aligned".to_owned());
    }
    if dkim.iter().any(|(verdict, props)| {
        if verdict != "pass" {
            return false;
        }
        let has_header_d = props.iter().any(|(key, _)| key == "header.d");
        aligned(
            props,
            if has_header_d {
                &["header.d"]
            } else {
                &["header.from"]
            },
            true,
        )
    }) {
        return (true, "dkim=pass aligned".to_owned());
    }
    (
        false,
        format!(
            "authentication failed ({})",
            trusted.chars().take(120).collect::<String>()
        ),
    )
}

#[derive(Debug, Clone)]
pub struct FetchedEmail {
    pub uid: String,
    pub sender_addr: String,
    pub sender_name: String,
    pub subject: String,
    pub message_id: String,
    pub in_reply_to: String,
    pub date: String,
    pub sender_authenticated: bool,
    pub auth_reason: String,
    pub body: String,
    pub attachments: Vec<ParsedAttachment>,
}

#[derive(Debug, Clone)]
pub struct HeaderCandidate {
    pub uid: String,
    pub sender_addr: String,
    pub sender_name: String,
    pub subject: String,
    pub message_id: String,
    pub in_reply_to: String,
    pub date: String,
    pub sender_authenticated: bool,
    pub auth_reason: String,
}

fn parse_header_candidate(
    uid: String,
    headers: &BTreeMap<String, Vec<String>>,
    authserv_id: &str,
) -> Option<HeaderCandidate> {
    let from_raw = header_first(headers, "from");
    let sender_addr = extract_email_address(from_raw);
    if sender_addr.is_empty() {
        return None;
    }
    if is_automated_sender(&sender_addr, headers) {
        return None;
    }
    let decoded_from = decode_header_value(from_raw);
    let sender_name = decoded_from
        .split('<')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_owned();
    let subject = decode_header_value(header_first(headers, "subject"));
    let subject = if subject.is_empty() {
        "(no subject)".to_owned()
    } else {
        subject
    };
    let (authenticated, reason) = verify_sender_authentication(headers, &sender_addr, authserv_id);
    Some(HeaderCandidate {
        uid,
        sender_addr,
        sender_name,
        subject,
        message_id: header_first(headers, "message-id").to_owned(),
        in_reply_to: header_first(headers, "in-reply-to").to_owned(),
        date: header_first(headers, "date").to_owned(),
        sender_authenticated: authenticated,
        auth_reason: reason,
    })
}

impl FetchedEmail {
    fn from_candidate(
        candidate: HeaderCandidate,
        body: String,
        attachments: Vec<ParsedAttachment>,
    ) -> Self {
        Self {
            uid: candidate.uid,
            sender_addr: candidate.sender_addr,
            sender_name: candidate.sender_name,
            subject: candidate.subject,
            message_id: candidate.message_id,
            in_reply_to: candidate.in_reply_to,
            date: candidate.date,
            sender_authenticated: candidate.sender_authenticated,
            auth_reason: candidate.auth_reason,
            body,
            attachments,
        }
    }
}

fn parse_full_email(
    candidate: HeaderCandidate,
    raw: &[u8],
    skip_attachments: bool,
    profile: Option<&Path>,
) -> FetchedEmail {
    let (headers_raw, body_raw) = split_headers_body(raw);
    let headers = parse_headers(headers_raw);
    let body = extract_text_from_entity(&headers, body_raw);
    let attachments = extract_attachments(&headers, body_raw, skip_attachments, profile);
    FetchedEmail::from_candidate(candidate, body, attachments)
}

// ── IMAP client ────────────────────────────────────────────────────────────

fn imap_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

struct ImapClient {
    stream: LineStream,
    tag: u32,
}

struct ImapFetch {
    ok: bool,
    literals: Vec<Vec<u8>>,
}

impl ImapClient {
    async fn connect(config: &EmailConfig) -> Result<Self> {
        let mut stream = LineStream::connect(
            &config.imap_host,
            config.imap_port,
            config.imap_security,
            config.imap_tls_verify,
        )
        .await?;
        let greeting = stream.read_line().await?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            bail!("IMAP greeting rejected: {greeting}");
        }
        if config.imap_security == MailSecurity::StartTls {
            let mut client = Self { stream, tag: 1 };
            let (ok, _) = client.command("STARTTLS", &[]).await?;
            if !ok {
                bail!("IMAP STARTTLS refused");
            }
            client.stream = client
                .stream
                .upgrade_tls(&config.imap_host, config.imap_tls_verify)
                .await?;
            stream = client.stream;
        }
        let mut client = Self { stream, tag: 1 };
        let (ok, _) = client
            .command(
                "LOGIN",
                &[imap_quote(&config.address), imap_quote(&config.password)],
            )
            .await?;
        if !ok {
            bail!("IMAP login failed");
        }
        // RFC 2971 ID: only when the server advertises the ID capability (servers without it may
        // answer an untagged BYE and close the connection). Failures are swallowed so servers
        // that reject ID still reach SELECT.
        let capabilities = client.capability().await.unwrap_or_default();
        if capabilities
            .iter()
            .any(|capability| capability.eq_ignore_ascii_case("ID"))
        {
            let version = env!("CARGO_PKG_VERSION");
            let payload = format!(
                "(\"name\" \"hermes-agent\" \"version\" \"{version}\" \"vendor\" \"NousResearch\" \"support-email\" \"noreply@nousresearch.com\")"
            );
            let _ = client.command("ID", &[payload]).await;
        }
        let (ok, _) = client.command("SELECT", &["INBOX".to_owned()]).await?;
        if !ok {
            bail!("IMAP SELECT INBOX failed");
        }
        Ok(client)
    }

    async fn capability(&mut self) -> Result<Vec<String>> {
        let (ok, lines) = self.command("CAPABILITY", &[]).await?;
        if !ok {
            bail!("IMAP CAPABILITY failed");
        }
        let mut capabilities = Vec::new();
        for line in lines {
            if let Some(rest) = line.strip_prefix("* CAPABILITY") {
                capabilities.extend(rest.split_whitespace().map(str::to_owned));
            }
        }
        Ok(capabilities)
    }

    fn next_tag(&mut self) -> String {
        let tag = format!("A{:04}", self.tag);
        self.tag += 1;
        tag
    }

    async fn command(&mut self, command: &str, args: &[String]) -> Result<(bool, Vec<String>)> {
        let tag = self.next_tag();
        let mut line = format!("{tag} {command}");
        for arg in args {
            line.push(' ');
            line.push_str(arg);
        }
        self.stream.write_line(&line).await?;
        let mut lines = Vec::new();
        loop {
            let response = self.stream.read_line().await?;
            if let Some(rest) = response.strip_prefix(&format!("{tag} ")) {
                let ok = rest.starts_with("OK");
                return Ok((ok, lines));
            }
            if response.starts_with(&tag) {
                return Ok((response.contains(" OK"), lines));
            }
            lines.push(response);
        }
    }

    async fn uid_search_unseen(&mut self) -> Result<Vec<String>> {
        let (ok, lines) = self.command("UID SEARCH", &["UNSEEN".to_owned()]).await?;
        if !ok {
            bail!("IMAP UID SEARCH failed");
        }
        let mut uids = Vec::new();
        for line in lines {
            if let Some(rest) = line.strip_prefix("* SEARCH") {
                uids.extend(rest.split_whitespace().map(str::to_owned));
            }
        }
        Ok(uids)
    }

    async fn uid_search_all(&mut self) -> Result<Vec<String>> {
        let (ok, lines) = self.command("UID SEARCH", &["ALL".to_owned()]).await?;
        if !ok {
            bail!("IMAP UID SEARCH failed");
        }
        let mut uids = Vec::new();
        for line in lines {
            if let Some(rest) = line.strip_prefix("* SEARCH") {
                uids.extend(rest.split_whitespace().map(str::to_owned));
            }
        }
        Ok(uids)
    }

    async fn uid_fetch(&mut self, uid: &str, what: &str) -> Result<ImapFetch> {
        let tag = self.next_tag();
        self.stream
            .write_line(&format!("{tag} UID FETCH {uid} {what}"))
            .await?;
        let mut literals = Vec::new();
        let ok;
        loop {
            let line = self.stream.read_line().await?;
            if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
                ok = rest.starts_with("OK");
                break;
            }
            if line.starts_with(&tag) {
                ok = line.contains(" OK");
                break;
            }
            if let Some(literal_start) = line.rfind('{')
                && line.trim_end().ends_with('}')
            {
                let end = line.trim_end().len() - 1;
                if let Ok(length) = line[literal_start + 1..end].trim().parse::<usize>() {
                    let bytes = self.stream.read_exact_bytes(length).await?;
                    literals.push(bytes);
                }
            }
        }
        Ok(ImapFetch { ok, literals })
    }

    async fn mark_seen(&mut self, uid: &str) -> Result<()> {
        let _ = self
            .command(
                "UID STORE",
                &[
                    uid.to_owned(),
                    "+FLAGS.SILENT".to_owned(),
                    "(\\Seen)".to_owned(),
                ],
            )
            .await?;
        Ok(())
    }

    async fn logout(mut self) {
        let _ = self.command("LOGOUT", &[]).await;
    }
}

// ── SMTP client ────────────────────────────────────────────────────────────

async fn smtp_read_response(stream: &mut LineStream) -> Result<(u16, String)> {
    loop {
        let line = stream.read_line().await?;
        if line.len() < 3 {
            bail!("malformed SMTP response: {line}");
        }
        let code: u16 = line[..3].parse().context("SMTP response code")?;
        if line.as_bytes().get(3) == Some(&b'-') {
            continue;
        }
        return Ok((code, line));
    }
}

async fn smtp_send_command(
    stream: &mut LineStream,
    expected: &[u16],
    command: &str,
) -> Result<String> {
    stream.write_line(command).await?;
    let (code, line) = smtp_read_response(stream).await?;
    if !expected.contains(&code) {
        bail!("SMTP command rejected ({code}): {line}");
    }
    Ok(line)
}

struct SmtpClient {
    stream: LineStream,
}

impl SmtpClient {
    async fn connect(config: &EmailConfig) -> Result<Self> {
        Self::connect_smtp_with(config, || async {
            LineStream::connect(
                &config.smtp_host,
                config.smtp_port,
                config.smtp_security,
                config.smtp_tls_verify,
            )
            .await
        })
        .await
    }

    /// SMTP connect with an injectable primary transport attempt and an IPv4-only fallback
    /// (upstream `_connect_smtp`: an unreachable IPv6 address must not wedge sends forever).
    async fn connect_smtp_with<F, Fut>(config: &EmailConfig, primary: F) -> Result<Self>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<LineStream>>,
    {
        let mut stream = match primary().await {
            Ok(stream) => stream,
            Err(primary_error) => match LineStream::connect_ipv4(
                &config.smtp_host,
                config.smtp_port,
                config.smtp_security,
                config.smtp_tls_verify,
            )
            .await
            {
                Ok(stream) => stream,
                Err(fallback_error) => {
                    return Err(primary_error
                        .context(format!("IPv4 SMTP fallback failed: {fallback_error:#}")));
                }
            },
        };
        let (code, greeting) = smtp_read_response(&mut stream).await?;
        if code != 220 {
            bail!("SMTP greeting rejected ({code}): {greeting}");
        }
        smtp_send_command(&mut stream, &[250], "EHLO localhost").await?;
        if config.smtp_security == MailSecurity::StartTls {
            smtp_send_command(&mut stream, &[220], "STARTTLS").await?;
            stream = stream
                .upgrade_tls(&config.smtp_host, config.smtp_tls_verify)
                .await?;
            smtp_send_command(&mut stream, &[250], "EHLO localhost").await?;
        }
        let mut client = Self { stream };
        client
            .authenticate(&config.address, &config.password)
            .await?;
        Ok(client)
    }

    async fn authenticate(&mut self, address: &str, password: &str) -> Result<()> {
        let token = base64_encode(format!("\0{address}\0{password}").as_bytes());
        self.stream
            .write_line(&format!("AUTH PLAIN {token}"))
            .await?;
        let (code, line) = smtp_read_response(&mut self.stream).await?;
        if code == 235 {
            return Ok(());
        }
        if code == 535 || code == 530 {
            bail!("SMTP authentication failed ({code}): {line}");
        }
        // Fallback AUTH LOGIN.
        self.stream.write_line("AUTH LOGIN").await?;
        let (code, _) = smtp_read_response(&mut self.stream).await?;
        if code != 334 {
            bail!("SMTP authentication failed ({code})");
        }
        self.stream
            .write_line(&base64_encode(address.as_bytes()))
            .await?;
        let (code, _) = smtp_read_response(&mut self.stream).await?;
        if code != 334 {
            bail!("SMTP authentication failed ({code})");
        }
        self.stream
            .write_line(&base64_encode(password.as_bytes()))
            .await?;
        let (code, line) = smtp_read_response(&mut self.stream).await?;
        if code != 235 {
            bail!("SMTP authentication failed ({code}): {line}");
        }
        Ok(())
    }

    async fn send_raw(&mut self, from: &str, to: &str, message: &str) -> Result<()> {
        smtp_send_command(&mut self.stream, &[250], &format!("MAIL FROM:<{from}>")).await?;
        smtp_send_command(&mut self.stream, &[250, 251], &format!("RCPT TO:<{to}>")).await?;
        smtp_send_command(&mut self.stream, &[354], "DATA").await?;
        let mut data = String::new();
        for line in message.replace("\r\n", "\n").split('\n') {
            if line.starts_with('.') {
                data.push('.');
            }
            data.push_str(line);
            data.push_str("\r\n");
        }
        if !data.ends_with("\r\n") {
            data.push_str("\r\n");
        }
        data.push_str(".\r\n");
        self.stream.write_all(data.as_bytes()).await?;
        self.stream.flush().await?;
        let (code, line) = smtp_read_response(&mut self.stream).await?;
        if code != 250 {
            bail!("SMTP DATA rejected ({code}): {line}");
        }
        Ok(())
    }

    async fn quit(mut self) {
        let _ = self.stream.write_line("QUIT").await;
    }
}

fn clean_header(value: &str) -> String {
    value.replace(['\r', '\n'], " ").trim().to_owned()
}

fn rfc2231_filename_param(filename: &str) -> String {
    let cleaned = clean_header(filename).replace('"', "'");
    if cleaned.is_ascii() {
        return format!("filename=\"{cleaned}\"");
    }
    let mut encoded = String::new();
    for byte in cleaned.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("filename*=utf-8''{encoded}")
}

fn wrap_base64_bytes(bytes: &[u8]) -> String {
    let encoded = base64_encode(bytes);
    encoded
        .as_bytes()
        .chunks(76)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[allow(clippy::too_many_arguments)]
fn build_message_with_charset(
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
    message_id: &str,
    date: &str,
    in_reply_to: Option<&str>,
    attachments: &[(String, Vec<u8>)],
    charset: OutboundCharset,
) -> String {
    let (charset_label, encoded_body) = encode_outbound_body(body, charset);
    let wrapped_body = wrap_base64_bytes(&encoded_body);
    let mut message = String::new();
    message.push_str(&format!("From: {from}\r\n"));
    message.push_str(&format!("To: {to}\r\n"));
    message.push_str(&format!(
        "Subject: {}\r\n",
        encode_header_with_charset(subject, charset)
    ));
    message.push_str(&format!("Date: {date}\r\n"));
    message.push_str(&format!("Message-ID: {message_id}\r\n"));
    if let Some(reply) = in_reply_to.filter(|value| !value.trim().is_empty()) {
        message.push_str(&format!("In-Reply-To: {}\r\n", clean_header(reply)));
        message.push_str(&format!("References: {}\r\n", clean_header(reply)));
    }
    message.push_str("MIME-Version: 1.0\r\n");
    if attachments.is_empty() {
        message.push_str(&format!(
            "Content-Type: text/plain; charset={charset_label}\r\n"
        ));
        message.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        message.push_str(&wrapped_body);
        return message;
    }
    let boundary = format!("hermes-{}", uuid::Uuid::new_v4().simple());
    message.push_str(&format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n"
    ));
    message.push_str(&format!("--{boundary}\r\n"));
    message.push_str(&format!(
        "Content-Type: text/plain; charset={charset_label}\r\n"
    ));
    message.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
    message.push_str(&wrapped_body);
    message.push_str("\r\n");
    for (filename, bytes) in attachments {
        message.push_str(&format!("--{boundary}\r\n"));
        message.push_str("Content-Type: application/octet-stream\r\n");
        message.push_str("Content-Transfer-Encoding: base64\r\n");
        message.push_str(&format!(
            "Content-Disposition: attachment; {}\r\n\r\n",
            rfc2231_filename_param(filename)
        ));
        let encoded = base64_encode(bytes);
        for chunk in encoded.as_bytes().chunks(76) {
            message.push_str(&String::from_utf8_lossy(chunk));
            message.push_str("\r\n");
        }
    }
    message.push_str(&format!("--{boundary}--\r\n"));
    message
}

// ── Adapter ────────────────────────────────────────────────────────────────

/// Structured fatal-error notification handed to an injected handler (gateway reconnect /
/// operator-alert seam; mirrors upstream `set_fatal_error_handler`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatalErrorInfo {
    pub code: String,
    pub detail: String,
    pub retryable: bool,
}

pub type EmailFatalErrorHandler =
    Arc<dyn Fn(FatalErrorInfo) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Per-account seen-UID snapshots surviving adapter recreation within this process (the
/// reconnect watcher builds a fresh adapter per retry).
static SEEN_UID_SNAPSHOTS: LazyLock<Mutex<HashMap<String, HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Result of one reconnect failure: the delay before the next retry, the attempt number and
/// whether this failure first crossed the continuous-outage attention threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectStep {
    pub delay_secs: u64,
    pub attempt: u32,
    pub needs_attention: bool,
}

/// Exponential reconnect backoff (30 s, 60 s, 120 s, ... capped at 300 s by default) with a
/// fake-clock-testable continuous-outage attention escalation (upstream `_reconnect_backoff`,
/// `_reconnect_needs_attention`).
#[derive(Debug, Clone)]
pub struct ReconnectWatcher {
    initial_secs: u64,
    max_secs: u64,
    attention_after_secs: u64,
    attempt: u32,
    queued_at: Option<f64>,
    attention_emitted: bool,
}

impl ReconnectWatcher {
    pub fn new(initial_secs: u64, max_secs: u64, attention_after_secs: u64) -> Self {
        let initial_secs = initial_secs.max(1);
        Self {
            initial_secs,
            max_secs: max_secs.max(initial_secs),
            attention_after_secs,
            attempt: 0,
            queued_at: None,
            attention_emitted: false,
        }
    }

    pub fn from_config(config: &EmailConfig) -> Self {
        Self::new(
            config.reconnect_initial_secs,
            config.reconnect_max_secs,
            config.reconnect_attention_after_secs,
        )
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn backoff_secs(&self, attempt: u32) -> u64 {
        let shift = attempt.saturating_sub(1).min(30);
        let delay = self
            .initial_secs
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX));
        delay.min(self.max_secs)
    }

    /// Record a failed attempt at `now` (seconds, injectable) and return the next retry step.
    pub fn record_failure(&mut self, now: f64) -> ReconnectStep {
        self.attempt = self.attempt.saturating_add(1);
        let queued_at = *self.queued_at.get_or_insert(now);
        let needs_attention = self.attention_after_secs > 0
            && !self.attention_emitted
            && now - queued_at >= self.attention_after_secs as f64;
        if needs_attention {
            self.attention_emitted = true;
        }
        ReconnectStep {
            delay_secs: self.backoff_secs(self.attempt),
            attempt: self.attempt,
            needs_attention,
        }
    }

    /// Reset the attempt counter and continuous-outage timer after a successful poll/connect.
    pub fn record_success(&mut self) {
        self.attempt = 0;
        self.queued_at = None;
        self.attention_emitted = false;
    }
}

struct Inner {
    config: EmailConfig,
    media_policy: Mutex<Option<MediaPolicy>>,
    seen_uids: Mutex<HashSet<String>>,
    baseline_done: Mutex<bool>,
    thread_context: Mutex<HashMap<String, (String, String)>>,
    stop: Mutex<Option<CancellationToken>>,
    connected: Mutex<bool>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
    fatal_handler: Mutex<Option<EmailFatalErrorHandler>>,
    pairing: Mutex<Option<PairingStore>>,
}

pub struct EmailPlatform {
    inner: std::sync::Arc<Inner>,
}

impl EmailPlatform {
    pub fn new(config: EmailConfig) -> Self {
        Self {
            inner: std::sync::Arc::new(Inner {
                config,
                media_policy: Mutex::new(None),
                seen_uids: Mutex::new(HashSet::new()),
                baseline_done: Mutex::new(false),
                thread_context: Mutex::new(HashMap::new()),
                stop: Mutex::new(None),
                connected: Mutex::new(false),
                fatal_error: Mutex::new(None),
                fatal_handler: Mutex::new(None),
                pairing: Mutex::new(None),
            }),
        }
    }

    /// Inject the profile pairing store used to admit approved senders (entry wiring opens it
    /// from `profile_root`; embedders/tests can supply their own).
    #[must_use]
    pub fn with_pairing_store(self, store: PairingStore) -> Self {
        *self
            .inner
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
        self
    }

    fn pairing_store(&self) -> Option<PairingStore> {
        if let Some(store) = self
            .inner
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Some(store);
        }
        let root = self.inner.config.profile.as_ref()?;
        let store = PairingStore::open(root, None).ok()?;
        *self
            .inner
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store.clone());
        Some(store)
    }

    /// Install a fatal-error notification callback (called on connect failures and mid-poll IMAP
    /// fetch failures; bounded, awaited detached from the poll loop path).
    pub fn set_fatal_error_handler(&self, handler: EmailFatalErrorHandler) {
        *self
            .inner
            .fatal_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handler);
    }

    fn snapshot_key(&self) -> String {
        let profile = self
            .inner
            .config
            .profile
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "default".to_owned());
        format!("{profile}|{}", self.inner.config.address)
    }

    fn update_seen_snapshot(&self) {
        let seen = self
            .inner
            .seen_uids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        SEEN_UID_SNAPSHOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.snapshot_key(), seen);
    }

    async fn notify_fatal(&self, info: FatalErrorInfo) {
        let handler = self
            .inner
            .fatal_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(handler) = handler {
            handler(info).await;
        }
    }

    async fn notify_current_fatal(&self) {
        if let Some((code, detail, retryable)) = self.fatal_error() {
            self.notify_fatal(FatalErrorInfo {
                code,
                detail,
                retryable,
            })
            .await;
        }
    }

    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        if let Some(inner) = std::sync::Arc::get_mut(&mut self.inner) {
            inner.config.profile = Some(profile.into());
        }
        self
    }

    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        if let Some(inner) = std::sync::Arc::get_mut(&mut self.inner) {
            *inner.media_policy.lock().unwrap() = Some(policy);
        }
        self
    }

    pub fn config(&self) -> &EmailConfig {
        &self.inner.config
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_fatal(&self, code: &str, detail: &str, retryable: bool) -> bool {
        eprintln!("[Email] {detail}");
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), detail.to_owned(), retryable));
        false
    }

    fn missing_config(&self) -> Option<&'static str> {
        let mut missing = Vec::new();
        if self.inner.config.address.is_empty() {
            missing.push("EMAIL_ADDRESS");
        }
        if self.inner.config.password.is_empty() {
            missing.push("EMAIL_PASSWORD");
        }
        if self.inner.config.imap_host.is_empty() {
            missing.push("EMAIL_IMAP_HOST");
        }
        if self.inner.config.smtp_host.is_empty() {
            missing.push("EMAIL_SMTP_HOST");
        }
        if missing.is_empty() {
            None
        } else {
            Some("missing email configuration")
        }
    }

    async fn probe_imap(&self, is_reconnect: bool) -> Result<()> {
        let mut client = ImapClient::connect(&self.inner.config).await?;
        let snapshot = if is_reconnect {
            SEEN_UID_SNAPSHOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&self.snapshot_key())
                .cloned()
        } else {
            None
        };
        if let Some(snapshot) = snapshot {
            // Same-process reconnect: restore the previous baseline so mail received during
            // the outage stays eligible for the next poll.
            *self
                .inner
                .seen_uids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        } else {
            let existing = client.uid_search_all().await?;
            {
                let mut seen = self
                    .inner
                    .seen_uids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for uid in existing {
                    seen.insert(uid);
                }
                if seen.len() > 2000 {
                    let sorted: BTreeSet<String> = seen.iter().cloned().collect();
                    *seen = sorted.into_iter().rev().take(1000).collect();
                }
            }
        }
        *self
            .inner
            .baseline_done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.update_seen_snapshot();
        client.logout().await;
        Ok(())
    }

    async fn probe_smtp(&self) -> Result<()> {
        let client = SmtpClient::connect(&self.inner.config).await?;
        client.quit().await;
        Ok(())
    }

    /// Poll once, deduplicate by UID, authorize before fetching the full message, and dispatch
    /// accepted messages into `inbound`.
    pub async fn poll_once(&self, inbound: &InboundSender) -> Result<usize> {
        let mut client = match ImapClient::connect(&self.inner.config).await {
            Ok(client) => client,
            Err(error) => {
                let detail = format!("IMAP fetch failed: {error:#}");
                self.set_fatal("email_imap_fetch_failed", &detail, true);
                self.notify_current_fatal().await;
                return Err(error);
            }
        };
        let unseen = match client.uid_search_unseen().await {
            Ok(uids) => uids,
            Err(error) => {
                let detail = format!("IMAP fetch failed: {error:#}");
                self.set_fatal("email_imap_fetch_failed", &detail, true);
                self.notify_current_fatal().await;
                client.logout().await;
                return Err(error);
            }
        };
        let mut dispatched = 0;
        let mut fetch_error: Option<String> = None;
        for uid in unseen {
            if self
                .inner
                .seen_uids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&uid)
            {
                continue;
            }
            let header_fetch = match client
                .uid_fetch(
                    &uid,
                    "(BODY.PEEK[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID IN-REPLY-TO DATE AUTHENTICATION-RESULTS)])",
                )
                .await
            {
                Ok(fetch) if fetch.ok => fetch,
                Ok(_) => continue,
                Err(error) => {
                    eprintln!("[Email] IMAP header fetch failed for UID {uid}: {error:#}");
                    fetch_error = Some(format!("IMAP header fetch failed for UID {uid}: {error:#}"));
                    break;
                }
            };
            let Some(raw_headers) = header_fetch.literals.first() else {
                continue;
            };
            if raw_headers.len() > MAX_PREAUTH_HEADER_BYTES {
                eprintln!("[Email] Unusable pre-authorization headers for UID {uid}, skipping");
                let _ = client.mark_seen(&uid).await;
                self.remember_seen(&uid);
                continue;
            }
            let headers = parse_headers(raw_headers);
            let candidate =
                parse_header_candidate(uid.clone(), &headers, &self.inner.config.authserv_id);
            let accepted = candidate
                .as_ref()
                .is_some_and(|candidate| self.sender_accepted(candidate));
            if !accepted {
                let _ = client.mark_seen(&uid).await;
                self.remember_seen(&uid);
                continue;
            }
            let full_fetch = match client.uid_fetch(&uid, "(RFC822)").await {
                Ok(fetch) if fetch.ok => fetch,
                Ok(_) => continue,
                Err(error) => {
                    eprintln!("[Email] IMAP full fetch failed for UID {uid}: {error:#}");
                    fetch_error = Some(format!("IMAP full fetch failed for UID {uid}: {error:#}"));
                    break;
                }
            };
            let Some(raw_email) = full_fetch.literals.first() else {
                self.remember_seen(&uid);
                continue;
            };
            let Some(candidate) = candidate else {
                continue;
            };
            let parsed = parse_full_email(
                candidate,
                raw_email,
                self.inner.config.skip_attachments,
                self.inner.config.profile.as_deref(),
            );
            self.remember_seen(&uid);
            self.dispatch_parsed(parsed, inbound).await;
            dispatched += 1;
        }
        client.logout().await;
        self.update_seen_snapshot();
        if let Some(detail) = fetch_error {
            self.set_fatal("email_imap_fetch_failed", &detail, true);
            self.notify_current_fatal().await;
        }
        Ok(dispatched)
    }

    fn remember_seen(&self, uid: &str) {
        let mut seen = self
            .inner
            .seen_uids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.insert(uid.to_owned());
        if seen.len() > 2000 {
            let sorted: BTreeSet<String> = seen.iter().cloned().collect();
            *seen = sorted.into_iter().rev().take(1000).collect();
        }
    }

    async fn dispatch_parsed(&self, email: FetchedEmail, inbound: &InboundSender) {
        let sender = email.sender_addr.clone();
        let body = email.body.trim().to_owned();
        let text = if !email.subject.is_empty() && !email.subject.starts_with("Re:") {
            format!("[Subject: {}]\n\n{body}", email.subject)
        } else {
            body.clone()
        };
        let text = if text.trim().is_empty() {
            "(empty email)".to_owned()
        } else {
            text
        };
        let kinds: HashSet<MessageType> = email.attachments.iter().map(|att| att.kind).collect();
        let message_type = if kinds.contains(&MessageType::Document) {
            MessageType::Document
        } else if kinds.contains(&MessageType::Photo) {
            MessageType::Photo
        } else {
            MessageType::Text
        };
        {
            let mut context = self
                .inner
                .thread_context
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            context.insert(
                sender.clone(),
                (email.subject.clone(), email.message_id.clone()),
            );
        }
        let name = if email.sender_name.is_empty() {
            sender.clone()
        } else {
            email.sender_name.clone()
        };
        let mut source = SessionSource::new(PlatformId::new("email"), sender.clone());
        source.chat_name = Some(name.clone());
        source.chat_type = ChatType::Dm;
        source.user_id = Some(sender);
        source.user_name = Some(name);
        source.message_id = Some(email.message_id.clone());
        let mut event = MessageEvent::text(source, text);
        event.message_type = message_type;
        event.message_id = Some(email.message_id.clone());
        event.reply_to_message_id = (!email.in_reply_to.is_empty()).then_some(email.in_reply_to);
        event.media = email
            .attachments
            .iter()
            .map(|attachment| MediaAttachment {
                kind: attachment.kind,
                location: attachment.path.clone(),
                mime_type: Some(attachment.media_type.clone()),
                file_name: Some(attachment.filename.clone()),
            })
            .collect();
        let _ = inbound.send(event).await;
    }

    fn allow_all_senders(&self) -> bool {
        let env = |name: &str| hermes_config::credentials::get(name);
        ["EMAIL_ALLOW_ALL_USERS", "GATEWAY_ALLOW_ALL_USERS"]
            .iter()
            .filter_map(|name| env(name))
            .any(|value| parse_truthy(&value))
    }

    /// Pre-dispatch sender gate: self, automated, allowlist/allow-all, and From authentication.
    pub fn sender_accepted(&self, candidate: &HeaderCandidate) -> bool {
        let sender = candidate.sender_addr.as_str();
        if sender == ascii_lower(&self.inner.config.address) {
            return false;
        }
        if is_automated_sender(sender, &BTreeMap::new()) {
            return false;
        }
        let env = |name: &str| hermes_config::credentials::get(name);
        let allowed_raw = env("EMAIL_ALLOWED_USERS").unwrap_or_default();
        let mut listed: HashSet<String> = HashSet::new();
        for raw in [
            allowed_raw.clone(),
            env("GATEWAY_ALLOWED_USERS").unwrap_or_default(),
        ] {
            for entry in allow_set(&raw) {
                listed.insert(ascii_lower(entry.trim()));
            }
        }
        let granted = if listed.contains(sender) {
            true
        } else if sender
            .split_once('@')
            .is_some_and(|(local, _)| listed.contains(&ascii_lower(local)))
        {
            return false;
        } else if self
            .pairing_store()
            .is_some_and(|store| store.is_approved("email", sender))
        {
            true
        } else {
            (allowed_raw.trim().is_empty() && self.allow_all_senders())
                || self.inner.config.answers_unknown_senders
        };
        if !granted {
            return false;
        }
        if self.inner.config.require_authenticated_sender && !candidate.sender_authenticated {
            eprintln!(
                "[Email] Dropping sender {} with unauthenticated From ({})",
                sender, candidate.auth_reason
            );
            return false;
        }
        true
    }

    fn message_id_domain(&self) -> String {
        self.inner
            .config
            .address
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_owned())
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| "localhost".to_owned())
    }

    fn new_message(
        &self,
        to: &str,
        body: &str,
        reply_to: Option<&str>,
        attachments: &[(String, Vec<u8>)],
    ) -> (String, String) {
        let context = self
            .inner
            .thread_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(to)
            .cloned();
        let subject = match context.as_ref() {
            Some((subject, _)) if !subject.is_empty() => {
                if subject.starts_with("Re:") {
                    subject.clone()
                } else {
                    format!("Re: {subject}")
                }
            }
            _ => "Re: Hermes Agent".to_owned(),
        };
        let original = reply_to
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                context
                    .as_ref()
                    .map(|(_, id)| id.clone())
                    .filter(|id| !id.is_empty())
            });
        let message_id = format!(
            "<hermes-{}@{}>",
            uuid::Uuid::new_v4()
                .simple()
                .to_string()
                .chars()
                .take(12)
                .collect::<String>(),
            self.message_id_domain()
        );
        let date = chrono::Utc::now().to_rfc2822();
        let message = build_message_with_charset(
            &self.inner.config.address,
            to,
            &subject,
            body,
            &message_id,
            &date,
            original.as_deref(),
            attachments,
            self.inner.config.outbound_charset,
        );
        (message_id, message)
    }

    async fn send_email(
        &self,
        chat_id: &str,
        body: &str,
        reply_to: Option<&str>,
        attachments: &[(String, Vec<u8>)],
    ) -> SendResult {
        let to = match extract_email_address(chat_id) {
            address if address == ascii_lower(chat_id.trim()) && !address.is_empty() => {
                chat_id.trim().to_owned()
            }
            _ => {
                return SendResult::failed(
                    format!("invalid email recipient: {chat_id}"),
                    SendErrorKind::BadFormat,
                );
            }
        };
        let (message_id, message) = self.new_message(&to, body, reply_to, attachments);
        let mut client = match SmtpClient::connect(&self.inner.config).await {
            Ok(client) => client,
            Err(error) => {
                let text = error.to_string();
                let kind = if text.contains("authentication failed") {
                    SendErrorKind::Forbidden
                } else if text.contains("rejected") {
                    SendErrorKind::BadFormat
                } else {
                    SendErrorKind::Transient
                };
                return SendResult::failed(format!("Email send failed: {text}"), kind);
            }
        };
        let result = client
            .send_raw(&self.inner.config.address, &to, &message)
            .await;
        client.quit().await;
        match result {
            Ok(()) => SendResult::ok(Some(message_id)),
            Err(error) => {
                let text = error.to_string();
                let kind = if text.contains("(5") {
                    SendErrorKind::BadFormat
                } else {
                    SendErrorKind::Transient
                };
                SendResult::failed(format!("Email send failed: {text}"), kind)
            }
        }
    }

    /// Connect with an explicit reconnect mode: `is_reconnect = true` restores the same-process
    /// seen-UID baseline instead of marking the whole mailbox seen again.
    pub async fn connect_with_reconnect(&self, is_reconnect: bool) -> Result<bool> {
        if let Some(message) = self.missing_config() {
            let detail = format!(
                "Not configured — {message}. Set EMAIL_ADDRESS, EMAIL_PASSWORD, EMAIL_IMAP_HOST and EMAIL_SMTP_HOST via env or platforms.email in config.yaml."
            );
            let ok = self.set_fatal("email_missing_configuration", &detail, false);
            self.notify_current_fatal().await;
            return Ok(ok);
        }
        if let Err(error) = self.probe_imap(is_reconnect).await {
            let detail = format!(
                "IMAP connection to {}:{} failed: {error:#}",
                self.inner.config.imap_host, self.inner.config.imap_port
            );
            let ok = self.set_fatal("email_imap_connect_error", &detail, true);
            self.notify_current_fatal().await;
            return Ok(ok);
        }
        if let Err(error) = self.probe_smtp().await {
            let text = error.to_string();
            if text.contains("authentication failed") {
                let detail = format!(
                    "SMTP authentication failed for {}: {text}. Check EMAIL_PASSWORD (for Gmail/Outlook this must be an app password).",
                    self.inner.config.address
                );
                let ok = self.set_fatal("email_auth_error", &detail, false);
                self.notify_current_fatal().await;
                return Ok(ok);
            }
            let detail = format!(
                "SMTP connection to {} failed: {text}",
                self.inner.config.smtp_host
            );
            let ok = self.set_fatal("email_smtp_connect_error", &detail, true);
            self.notify_current_fatal().await;
            return Ok(ok);
        }
        if self.inner.config.require_authenticated_sender
            && self.inner.config.authserv_id.is_empty()
        {
            eprintln!(
                "[Email] authserv-id is not configured; refusing to trust Authentication-Results. Set EMAIL_AUTHSERV_ID or platforms.email.authserv_id, or set EMAIL_TRUST_FROM_HEADER=true / require_authenticated_sender: false."
            );
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        Ok(true)
    }

    fn validate_outbound_media(&self, location: &str) -> Option<SendResult> {
        let policy = self
            .inner
            .media_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let now = now_epoch();
        if policy.validate(location, now).is_none() {
            return Some(SendResult::failed(
                format!("media delivery blocked by policy: {location}"),
                SendErrorKind::Forbidden,
            ));
        }
        None
    }
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[async_trait]
impl Platform for EmailPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("email")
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

    async fn connect(&self) -> Result<bool> {
        EmailPlatform::connect_with_reconnect(self, false).await
    }

    async fn disconnect(&self) -> Result<()> {
        if let Some(stop) = self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let mut watcher = ReconnectWatcher::from_config(&self.inner.config);
        loop {
            let wait = match self.poll_once(&inbound).await {
                Ok(_) => {
                    watcher.record_success();
                    Duration::from_secs(self.inner.config.poll_interval_secs)
                }
                Err(error) => {
                    eprintln!("[Email] Poll error: {error:#}");
                    let step = watcher.record_failure(now_epoch());
                    if step.needs_attention {
                        self.notify_fatal(FatalErrorInfo {
                            code: "email_reconnect_needs_attention".to_owned(),
                            detail: format!(
                                "Email mailbox {} has been failing to reconnect for {}s (attempt {}); retrying every {}s",
                                self.inner.config.address,
                                self.inner.config.reconnect_attention_after_secs,
                                step.attempt,
                                step.delay_secs
                            ),
                            retryable: true,
                        })
                        .await;
                    }
                    Duration::from_secs(step.delay_secs)
                }
            };
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = stop.cancelled() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let limit = self.inner.config.max_message_length;
        let chunks = chunk_markdown_message_with(content, limit, |part| part.chars().count());
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let result = self.send_email(chat_id, chunk, reply_to, &[]).await;
            if !result.success {
                let mut failed = result;
                failed.continuation_message_ids = continuation;
                failed.mark_partial_delivery(index, chunks.len());
                return failed;
            }
            if let Some(id) = result.message_id {
                if index + 1 < chunks.len() {
                    continuation.push(id.clone());
                }
                last_id = Some(id);
            }
        }
        SendResult {
            success: true,
            message_id: last_id,
            continuation_message_ids: continuation,
            ..SendResult::default()
        }
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_in(chat_id, media, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.validate_outbound_media(&media.location) {
            return blocked;
        }
        let path = Path::new(&media.location);
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return SendResult::failed(
                    format!("could not read attachment {}: {error}", media.location),
                    SendErrorKind::NotFound,
                );
            }
        };
        let filename = media
            .file_name
            .clone()
            .or_else(|| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "attachment".to_owned());
        self.send_email(
            chat_id,
            caption.unwrap_or(""),
            reply_to,
            &[(filename, bytes)],
        )
        .await
    }

    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let mut body_parts: Vec<String> = Vec::new();
        let mut attachments: Vec<(String, Vec<u8>)> = Vec::new();
        for (location, alt_text) in images {
            let alt = alt_text.trim();
            if !alt.is_empty() {
                body_parts.push(alt.to_owned());
            }
            if location.starts_with("http://") || location.starts_with("https://") {
                body_parts.push(format!("Image: {location}"));
                continue;
            }
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                continue;
            }
            if let Some(blocked) = self.validate_outbound_media(path_text) {
                return blocked;
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| "image.png".to_owned());
            attachments.push((filename, bytes));
        }
        if attachments.is_empty() && body_parts.is_empty() {
            return SendResult::failed("no valid images in batch", SendErrorKind::BadFormat);
        }
        let body = body_parts.join("\n\n");
        let result = self.send_email(chat_id, &body, None, &attachments).await;
        if result.success {
            return result;
        }
        // Fall back to per-image delivery (text/link body or individual attachments).
        let mut delivered = false;
        for (location, alt_text) in images {
            let media = MediaAttachment {
                kind: MessageType::Photo,
                location: location.clone(),
                mime_type: None,
                file_name: None,
            };
            let alt = alt_text.trim();
            let result = self
                .send_media_in(
                    chat_id,
                    &media,
                    (!alt.is_empty()).then_some(alt),
                    None,
                    metadata,
                )
                .await;
            delivered |= result.success;
        }
        if delivered {
            SendResult::ok(None)
        } else {
            result
        }
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let subject = self
            .inner
            .thread_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .map(|(subject, _)| subject.clone())
            .unwrap_or_default();
        serde_json::json!({"name": chat_id, "type": "dm", "chat_id": chat_id, "subject": subject})
    }
}

/// Registry entry. Enabled with all four credentials or an explicit `platforms.email` block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "email",
        "Email",
        PlatformSource::Builtin,
        &[
            "EMAIL_ADDRESS",
            "EMAIL_PASSWORD",
            "EMAIL_IMAP_HOST",
            "EMAIL_SMTP_HOST",
        ],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = EmailConfig::from_extra(&config.extra, &env);
            if parsed.address.is_empty() || parsed.password.is_empty() {
                eprintln!("[email] EMAIL_ADDRESS and EMAIL_PASSWORD are required");
                return None;
            }
            let mut platform = EmailPlatform::new(parsed);
            if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                let root = PathBuf::from(root);
                if let Ok(store) = PairingStore::open(&root, None) {
                    platform = platform.with_pairing_store(store);
                }
                platform = platform
                    .with_media_policy(MediaPolicy::from_profile(&root))
                    .with_profile(root);
            }
            Some(Box::new(platform) as Box<dyn Platform>)
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_email)
}

#[cfg(test)]
mod tests;
