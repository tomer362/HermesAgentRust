//! Minimal pure-Tokio WebSocket + Chrome DevTools Protocol client.
//!
//! Supports plaintext `ws://` and TLS `wss://` endpoints (rustls + webpki roots), plus an
//! HTTP CONNECT proxy for non-loopback targets honoring `HTTP(S)_PROXY`/`ALL_PROXY` and
//! `NO_PROXY` (loopback always bypasses proxies). Discovery and endpoint resolution reject
//! unsupported schemes with a clear error instead of silently downgrading.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

static URL_USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^/@\s:]+):[^/@\s]*@").expect("url userinfo regex")
});

fn mask_cdp_path_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'/' && bytes.get(index + 1).is_some_and(|next| *next != b'/') {
            let start = index + 1;
            let mut end = start;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'/' | b'?' | b'#' | b' ' | b'\t' | b'\r' | b'\n' | b'\'' | b'"' | b'<' | b'>'
                )
            {
                end += 1;
            }
            let segment = &text[start..end];
            let devtools_id = text[..index].ends_with("/devtools/browser/")
                || text[..index].ends_with("/devtools/page/")
                || text[..index].ends_with("/devtools/worker/");
            let chrome_id = segment.len() == 32 && segment.bytes().all(|b| b.is_ascii_hexdigit());
            let uuid = segment.len() == 36
                && segment.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                });
            if segment.len() >= 32 && !(devtools_id && (chrome_id || uuid)) {
                out.push('/');
                out.push_str("***");
                index = end;
                continue;
            }
        }
        out.push(bytes[index] as char);
        index += 1;
    }
    out
}

/// Mask CDP discovery tokens and URL userinfo before an endpoint or error reaches the model.
pub fn redact_cdp_url(value: &str) -> String {
    let redacted = crate::redact::redact_sensitive_text(value, true);
    let masked = mask_cdp_path_tokens(&redacted);
    URL_USERINFO
        .replace_all(&masked, "${1}${2}:***@")
        .into_owned()
}

/// True for endpoints this client can dial directly (`ws://` or `wss://`).
pub fn is_supported_ws_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("ws://") || lower.starts_with("wss://")
}

#[derive(Clone, Debug)]
struct WsTarget {
    host: String,
    port: u16,
    path: String,
    secure: bool,
}

fn parse_ws_url(url: &str) -> Result<WsTarget, String> {
    let trimmed = url.trim();
    let (rest, secure, default_port) = if let Some(rest) = trimmed.strip_prefix("ws://") {
        (rest, false, 80u16)
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        (rest, true, 443u16)
    } else {
        return Err(format!(
            "CDP endpoint is not a ws:// or wss:// URL: {}",
            redact_cdp_url(trimmed)
        ));
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("CDP endpoint authority is invalid".to_owned());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, tail)) = stripped.split_once(']') else {
            return Err("CDP endpoint has an unterminated IPv6 host".to_owned());
        };
        let port = match tail.strip_prefix(':') {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| "CDP endpoint has an invalid port".to_owned())?,
            None if tail.is_empty() => default_port,
            None => return Err("CDP endpoint host is invalid".to_owned()),
        };
        (host.to_owned(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let port = port
            .parse::<u16>()
            .map_err(|_| "CDP endpoint has an invalid port".to_owned())?;
        (host.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };
    if host.is_empty() {
        return Err("CDP endpoint has no host".to_owned());
    }
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    Ok(WsTarget {
        host,
        port,
        path,
        secure,
    })
}

// ── SHA-1 (RFC 3174) for the WebSocket accept key ────────────────────────────────────────────
#[allow(clippy::chunks_exact_to_as_chunks)]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (index, word) in [h0, h1, h2, h3, h4].into_iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub(crate) fn accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    BASE64.encode(sha1(&input))
}

pub(crate) fn encode_frame(opcode: u8, payload: &[u8], mask: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0f));
    let mask_bit = if mask { 0x80 } else { 0 };
    let length = payload.len();
    if length < 126 {
        out.push(mask_bit | length as u8);
    } else if length <= u16::MAX as usize {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(length as u64).to_be_bytes());
    }
    if mask {
        let key = [0x37u8, 0xFA, 0x21, 0x3D];
        out.extend_from_slice(&key);
        for (index, byte) in payload.iter().enumerate() {
            out.push(byte ^ key[index % 4]);
        }
    } else {
        out.extend_from_slice(payload);
    }
    out
}

#[derive(Debug)]
pub(crate) struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

pub(crate) async fn read_frame<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Option<Frame>, String> {
    let mut header = [0u8; 2];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(format!("CDP WebSocket read failed: {error}")),
    }
    let fin = header[0] & 0x80 != 0;
    let opcode = header[0] & 0x0f;
    let masked = header[1] & 0x80 != 0;
    let length_code = header[1] & 0x7f;
    let length = match length_code {
        0..=125 => length_code as u64,
        126 => {
            let mut bytes = [0u8; 2];
            reader
                .read_exact(&mut bytes)
                .await
                .map_err(|error| format!("CDP WebSocket length read failed: {error}"))?;
            u64::from(u16::from_be_bytes(bytes))
        }
        127 => {
            let mut bytes = [0u8; 8];
            reader
                .read_exact(&mut bytes)
                .await
                .map_err(|error| format!("CDP WebSocket length read failed: {error}"))?;
            u64::from_be_bytes(bytes)
        }
        _ => unreachable!(),
    };
    if length > MAX_FRAME_BYTES as u64 {
        return Err("CDP WebSocket frame exceeds the 64 MiB bound".to_owned());
    }
    let mut mask = [0u8; 4];
    if masked {
        reader
            .read_exact(&mut mask)
            .await
            .map_err(|error| format!("CDP WebSocket mask read failed: {error}"))?;
    }
    let mut payload = vec![0u8; length as usize];
    if length > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|error| format!("CDP WebSocket payload read failed: {error}"))?;
    }
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some(Frame {
        fin,
        opcode,
        payload,
    }))
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

struct BoxedIo(Box<dyn AsyncReadWrite>);

impl AsyncRead for BoxedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for BoxedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

type BoxedWriter = WriteHalf<BoxedIo>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProxyConfig {
    host: String,
    port: u16,
    authorization: Option<String>,
}

fn is_loopback_host(host: &str) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "::1" | "0:0:0:0:0:0:0:1")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn no_proxy_matches(raw: &str, host: &str, port: u16) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    for entry in raw.split(',') {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let entry = entry.strip_prefix('.').unwrap_or(&entry).to_owned();
        let (pattern, entry_port) = match entry.rsplit_once(':') {
            Some((pattern, port_text))
                if !pattern.contains(':') && port_text.parse::<u16>().is_ok() =>
            {
                (pattern.to_owned(), port_text.parse::<u16>().ok())
            }
            _ => (entry, None),
        };
        if entry_port.is_some_and(|entry_port| entry_port != port) {
            continue;
        }
        if host == pattern || host.ends_with(&format!(".{pattern}")) {
            return true;
        }
    }
    false
}

fn parse_proxy_url(raw: &str) -> Result<ProxyConfig, String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .ok_or_else(|| {
            "CDP proxy must be an http:// proxy URL (TLS to the proxy is not supported)".to_owned()
        })?;
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    if hostport.is_empty() {
        return Err("CDP proxy URL has no host".to_owned());
    }
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        let (host, tail) = stripped
            .split_once(']')
            .ok_or_else(|| "CDP proxy URL has an unterminated IPv6 host".to_owned())?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| "CDP proxy URL has an invalid port".to_owned())?,
            None => 8080,
        };
        (host.to_owned(), port)
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        let port = port
            .parse::<u16>()
            .map_err(|_| "CDP proxy URL has an invalid port".to_owned())?;
        (host.to_owned(), port)
    } else {
        (hostport.to_owned(), 8080)
    };
    if host.is_empty() {
        return Err("CDP proxy URL has no host".to_owned());
    }
    let authorization = userinfo.map(|userinfo| {
        let decoded = userinfo.replace("%3A", ":").replace("%40", "@");
        format!("Basic {}", BASE64.encode(decoded))
    });
    Ok(ProxyConfig {
        host,
        port,
        authorization,
    })
}

fn proxy_from_env(
    host: &str,
    port: u16,
    secure: bool,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<Option<ProxyConfig>, String> {
    if is_loopback_host(host) {
        return Ok(None);
    }
    if let Some(no_proxy) = env("NO_PROXY").or_else(|| env("no_proxy"))
        && no_proxy_matches(&no_proxy, host, port)
    {
        return Ok(None);
    }
    let candidates: &[&str] = if secure {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for name in candidates {
        if let Some(raw) = env(name).filter(|value| !value.trim().is_empty()) {
            return parse_proxy_url(&raw).map(Some);
        }
    }
    Ok(None)
}

fn tls_connector() -> Result<TlsConnector, String> {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let provider = rustls::crypto::ring::default_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("CDP TLS protocol configuration failed: {error}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn connect_via_proxy(
    proxy: &ProxyConfig,
    target: &WsTarget,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|error| format!("Could not connect to CDP proxy: {error}"))?;
    let _ = stream.set_nodelay(true);
    let authority = if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if let Some(auth) = &proxy.authorization {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    let exchange = async {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| format!("CDP proxy CONNECT write failed: {error}"))?;
        stream
            .flush()
            .await
            .map_err(|error| format!("CDP proxy CONNECT flush failed: {error}"))?;
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            if response.len() >= MAX_HANDSHAKE_BYTES {
                return Err("CDP proxy CONNECT response exceeded its bound".to_owned());
            }
            let read = stream
                .read(&mut byte)
                .await
                .map_err(|error| format!("CDP proxy CONNECT read failed: {error}"))?;
            if read == 0 {
                return Err("CDP proxy closed during CONNECT".to_owned());
            }
            response.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&response);
        let status = text.lines().next().unwrap_or("");
        let success = status
            .split_whitespace()
            .nth(1)
            .is_some_and(|code| code.starts_with('2'));
        if !success {
            return Err(format!("CDP proxy CONNECT refused: {status}"));
        }
        Ok(())
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok(())) => Ok(stream),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("CDP proxy CONNECT timed out".to_owned()),
    }
}

async fn connect_stream(
    target: &WsTarget,
    timeout: Duration,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<BoxedIo, String> {
    let proxy = proxy_from_env(&target.host, target.port, target.secure, env)?;
    let tcp = match proxy {
        Some(proxy) => connect_via_proxy(&proxy, target, timeout).await?,
        None => {
            let connect = TcpStream::connect((target.host.as_str(), target.port));
            let stream = tokio::time::timeout(timeout, connect)
                .await
                .map_err(|_| "CDP WebSocket connect timed out".to_owned())?
                .map_err(|error| format!("Could not connect to CDP endpoint: {error}"))?;
            let _ = stream.set_nodelay(true);
            stream
        }
    };
    if !target.secure {
        return Ok(BoxedIo(Box::new(tcp)));
    }
    let server_name = rustls::pki_types::ServerName::try_from(target.host.clone())
        .map_err(|error| format!("CDP TLS server name is invalid: {error}"))?;
    let connector = tls_connector()?;
    let tls = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| "CDP TLS handshake timed out".to_owned())?
        .map_err(|error| format!("CDP TLS handshake failed: {error}"))?;
    Ok(BoxedIo(Box::new(tls)))
}

async fn write_all_frame(
    writer: &Arc<Mutex<BoxedWriter>>,
    opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let frame = encode_frame(opcode, payload, true);
    let mut guard = writer.lock().await;
    guard
        .write_all(&frame)
        .await
        .map_err(|error| format!("CDP WebSocket write failed: {error}"))?;
    guard
        .flush()
        .await
        .map_err(|error| format!("CDP WebSocket flush failed: {error}"))
}

async fn handshake(
    stream: &mut BoxedIo,
    target: &WsTarget,
    timeout: Duration,
) -> Result<(), String> {
    let key = BASE64.encode(uuid::Uuid::new_v4().as_bytes());
    let default_port = if target.secure { 443 } else { 80 };
    let host_header = if target.port == default_port {
        if target.host.contains(':') {
            format!("[{}]", target.host)
        } else {
            target.host.clone()
        }
    } else if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        target.path, host_header, key
    );
    let exchange = async {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| format!("CDP connection write failed: {error}"))?;
        stream
            .flush()
            .await
            .map_err(|error| format!("CDP connection flush failed: {error}"))?;
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            if response.len() >= MAX_HANDSHAKE_BYTES {
                return Err("CDP handshake response exceeded its bound".to_owned());
            }
            let read = stream
                .read(&mut byte)
                .await
                .map_err(|error| format!("CDP handshake read failed: {error}"))?;
            if read == 0 {
                return Err("CDP endpoint closed during the WebSocket handshake".to_owned());
            }
            response.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&response);
        let status = text.lines().next().unwrap_or("");
        if !status.contains(" 101 ") {
            return Err(format!("CDP WebSocket upgrade refused: {status}"));
        }
        let expected = accept_key(&key);
        let saw_accept = text.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("sec-websocket-accept") && value.trim() == expected
            })
        });
        if !saw_accept {
            return Err("CDP WebSocket upgrade returned an invalid accept key".to_owned());
        }
        Ok(())
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(result) => result,
        Err(_) => Err("CDP WebSocket handshake timed out".to_owned()),
    }
}

/// One connected CDP WebSocket. Requests are multiplexed by protocol id; events are
/// delivered on an optional broadcast channel.
pub struct CdpClient {
    endpoint: String,
    writer: Arc<Mutex<BoxedWriter>>,
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: AtomicU64,
    events: broadcast::Sender<Value>,
    reader: JoinHandle<()>,
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl CdpClient {
    pub async fn connect(endpoint: &str, timeout: Duration) -> Result<Self, String> {
        Self::connect_with_env(endpoint, timeout, &|name| std::env::var(name).ok()).await
    }

    async fn connect_with_env(
        endpoint: &str,
        timeout: Duration,
        env: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Result<Self, String> {
        let target = parse_ws_url(endpoint)?;
        let mut stream = connect_stream(&target, timeout, env).await?;
        handshake(&mut stream, &target, timeout).await?;
        let (mut read_half, write_half) = tokio::io::split(stream);
        let writer = Arc::new(Mutex::new(write_half));
        let pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
        let (events, _) = broadcast::channel(256);
        let reader = {
            let pending = Arc::clone(&pending);
            let events = events.clone();
            let writer = Arc::clone(&writer);
            tokio::spawn(async move {
                let mut fragment: Vec<u8> = Vec::new();
                let mut fragment_opcode: Option<u8> = None;
                loop {
                    let frame = match read_frame(&mut read_half).await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break,
                        Err(_) => break,
                    };
                    match frame.opcode {
                        0x9 => {
                            let _ = write_all_frame(&writer, 0xA, &frame.payload).await;
                        }
                        0xA => {}
                        0x8 => {
                            let _ = write_all_frame(&writer, 0x8, &[]).await;
                            break;
                        }
                        0x0..=0x2 => {
                            if frame.opcode != 0x0 {
                                fragment.clear();
                                fragment_opcode = Some(frame.opcode);
                            }
                            fragment.extend_from_slice(&frame.payload);
                            if fragment.len() > MAX_FRAME_BYTES {
                                break;
                            }
                            if frame.fin {
                                let opcode = fragment_opcode.take().unwrap_or(0x1);
                                let payload = std::mem::take(&mut fragment);
                                if opcode == 0x1
                                    && let Ok(message) = serde_json::from_slice::<Value>(&payload)
                                {
                                    if let Some(id) = message.get("id").and_then(Value::as_u64) {
                                        let waiter = pending
                                            .lock()
                                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                                            .remove(&id);
                                        if let Some(waiter) = waiter {
                                            let _ = waiter.send(message);
                                        }
                                    } else {
                                        let _ = events.send(message);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
            })
        };
        Ok(Self {
            endpoint: endpoint.to_owned(),
            writer,
            pending,
            next_id: AtomicU64::new(1),
            events,
            reader,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut envelope = json!({
            "id": id,
            "method": method,
            "params": if params.is_null() { json!({}) } else { params },
        });
        if let Some(session_id) = session_id {
            envelope["sessionId"] = json!(session_id);
        }
        let text = serde_json::to_string(&envelope)
            .map_err(|error| format!("Could not serialize CDP request: {error}"))?;
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, sender);
        if let Err(error) = write_all_frame(&self.writer, 0x1, text.as_bytes()).await {
            self.pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
            return Err(error);
        }
        let cancelled = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = cancelled => {
                self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
                Err("CDP call cancelled".to_owned())
            }
            _ = tokio::time::sleep(timeout) => {
                self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
                Err(format!("CDP call timed out after {}s", timeout.as_secs_f64()))
            }
            reply = receiver => {
                match reply {
                    Ok(message) => {
                        if let Some(error) = message.get("error") {
                            Err(format!("CDP error: {error}"))
                        } else {
                            Ok(message.get("result").cloned().unwrap_or(Value::Null))
                        }
                    }
                    Err(_) => Err("CDP connection closed while waiting for a response".to_owned()),
                }
            }
        }
    }

    /// Raw call in the shape upstream's `browser_cdp` exposes: optional target attaches a
    /// flattened page session over the browser-level socket.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        target_id: Option<&str>,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        let mut session_id: Option<String> = None;
        if let Some(target_id) = target_id {
            let attached = self
                .request(
                    "Target.attachToTarget",
                    json!({"targetId": target_id, "flatten": true}),
                    None,
                    timeout,
                    cancel,
                )
                .await
                .map_err(|error| format!("Target.attachToTarget failed: {error}"))?;
            let Some(id) = attached.get("sessionId").and_then(Value::as_str) else {
                return Err("Target.attachToTarget did not return a sessionId".to_owned());
            };
            session_id = Some(id.to_owned());
        }
        self.request(method, params, session_id.as_deref(), timeout, cancel)
            .await
    }
}

/// Result paths whose payload is always opaque base64 and must not be text-redacted.
fn always_binary_paths(method: &str) -> &'static [&'static [&'static str]] {
    match method {
        "Page.captureScreenshot" => &[&["data"]],
        "Page.printToPDF" => &[&["data"]],
        "Network.streamResourceContent" => &[&["bufferedData"]],
        "HeadlessExperimental.beginFrame" => &[&["screenshotData"]],
        "CacheStorage.requestCachedResponse" => &[&["response", "body"]],
        _ => &[],
    }
}

fn flagged_binary_paths(method: &str) -> &'static [&'static [&'static str]] {
    match method {
        "Network.getResponseBody" | "Fetch.getResponseBody" => &[&["body"]],
        "IO.read" => &[&["data"]],
        "Network.getRequestPostData" => &[&["postData"]],
        _ => &[],
    }
}

fn descend_paths<'a>(paths: &[&'a [&'a str]], key: &str) -> Vec<&'a [&'a str]> {
    paths
        .iter()
        .filter(|path| path.len() > 1 && path[0] == key)
        .map(|path| &path[1..])
        .collect()
}

fn redact_cdp_value(value: &Value, always: &[&[&str]], flagged: &[&[&str]], depth: usize) -> Value {
    if depth >= 32 {
        return json!("[CDP result depth limit reached]");
    }
    match value {
        Value::String(text) => Value::String(crate::redact::redact_sensitive_text(text, true)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_cdp_value(item, always, flagged, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let base64_flagged = map.get("base64Encoded").and_then(Value::as_bool) == Some(true);
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let leaf =
                    |paths: &[&[&str]]| paths.iter().any(|path| path.len() == 1 && path[0] == key);
                let opaque = leaf(always) || (base64_flagged && leaf(flagged));
                let next_always = descend_paths(always, key);
                let next_flagged = descend_paths(flagged, key);
                let out_key = crate::redact::redact_sensitive_text(key, true);
                let redacted_item = if opaque && matches!(item, Value::String(_)) {
                    item.clone()
                } else {
                    redact_cdp_value(item, &next_always, &next_flagged, depth + 1)
                };
                out.insert(out_key, redacted_item);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Redact a CDP method result, preserving protocol-declared opaque base64 payloads.
pub fn redact_cdp_result(method: &str, result: &Value) -> Value {
    redact_cdp_value(
        result,
        always_binary_paths(method),
        flagged_binary_paths(method),
        0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn sha1_and_accept_key_match_rfc_6455() {
        let digest = sha1(b"abc");
        assert_eq!(
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn redaction_keeps_opaque_binary_and_redacts_text() {
        let screenshot = json!({"data": "gAAAA-secret-looking-base64"});
        assert_eq!(
            redact_cdp_result("Page.captureScreenshot", &screenshot)["data"],
            "gAAAA-secret-looking-base64"
        );
        let body = json!({"body": "sk-1234567890abcdefghijklmnop", "base64Encoded": false});
        let redacted = redact_cdp_result("Network.getResponseBody", &body);
        assert_ne!(redacted["body"], "sk-1234567890abcdefghijklmnop");
        let binary = json!({"body": "gAAAA-secret-looking-base64", "base64Encoded": true});
        assert_eq!(
            redact_cdp_result("Network.getResponseBody", &binary)["body"],
            "gAAAA-secret-looking-base64"
        );
    }

    #[test]
    fn redacts_gateway_tokens_in_cdp_urls() {
        let raw = "ws://127.0.0.1:9222/abcdefghijklmnopqrstuvwxyz0123456789/devtools/page/x";
        let masked = redact_cdp_url(raw);
        assert!(!masked.contains("abcdefghijklmnopqrstuvwxyz0123456789"));
    }

    async fn fake_ws_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&request);
            let key = text
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_owned())
                    })
                })
                .unwrap();
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept_key(&key)
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            // Event first, then response to the real request.
            stream
                .write_all(&encode_frame(
                    0x1,
                    br#"{"method":"Page.loadEventFired","params":{}}"#,
                    false,
                ))
                .await
                .unwrap();
            let frame = read_frame(&mut stream).await.unwrap().unwrap();
            assert_eq!(frame.opcode, 1);
            let request: Value = serde_json::from_slice(&frame.payload).unwrap();
            let id = request["id"].as_u64().unwrap();
            let method = request["method"].as_str().unwrap();
            let reply = match method {
                "Target.attachToTarget" => json!({"id": id, "result": {"sessionId": "session-1"}}),
                "Runtime.evaluate" => json!({"id": id, "result": {"result": {"value": 42}}}),
                "Target.getTargets" => {
                    json!({"id": id, "result": {"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}})
                }
                _ => json!({"id": id, "result": {"ok": true}}),
            };
            stream
                .write_all(&encode_frame(0x1, reply.to_string().as_bytes(), false))
                .await
                .unwrap();
        });
        (format!("ws://{address}/devtools/browser/test"), handle)
    }

    #[test]
    fn parses_wss_endpoints_and_proxy_routing() {
        let target = parse_ws_url("wss://cdp.example:443/devtools/browser/id").unwrap();
        assert!(target.secure);
        assert_eq!(target.host, "cdp.example");
        assert_eq!(target.port, 443);
        let default_port = parse_ws_url("wss://cdp.example/devtools/browser/id").unwrap();
        assert_eq!(default_port.port, 443);
        assert!(is_supported_ws_url("wss://cdp.example/devtools/browser/id"));
        assert!(is_supported_ws_url(
            "ws://127.0.0.1:9222/devtools/browser/id"
        ));
        assert!(!is_supported_ws_url("http://127.0.0.1:9222"));

        let loopback = proxy_from_env("127.0.0.1", 9222, false, &|name| {
            (name == "HTTP_PROXY").then(|| "http://proxy.test:8080".to_owned())
        })
        .unwrap();
        assert!(loopback.is_none());
        let bypassed = proxy_from_env("example.com", 80, false, &|name| match name {
            "HTTP_PROXY" => Some("http://proxy.test:8080".to_owned()),
            "NO_PROXY" => Some(".example.com".to_owned()),
            _ => None,
        })
        .unwrap();
        assert!(bypassed.is_none());
        let proxied = proxy_from_env("1.1.1.1", 443, true, &|name| match name {
            "HTTPS_PROXY" => Some("http://user:pass@proxy.test:3128".to_owned()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(proxied.host, "proxy.test");
        assert_eq!(proxied.port, 3128);
        assert_eq!(proxied.authorization.as_deref(), Some("Basic dXNlcjpwYXNz"));
        assert!(parse_proxy_url("https://proxy.test:3128").is_err());
        assert!(tls_connector().is_ok());
    }

    #[tokio::test]
    async fn proxy_connect_tunnel_reaches_fake_cdp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut connect_request = Vec::new();
            let mut byte = [0u8; 1];
            while !connect_request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                connect_request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&connect_request).into_owned();
            assert!(
                text.starts_with("CONNECT cdp.invalid:80 HTTP/1.1"),
                "{text}"
            );
            assert!(
                text.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"),
                "{text}"
            );
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&request);
            let key = text
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_owned())
                    })
                })
                .unwrap();
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept_key(&key)
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let frame = read_frame(&mut stream).await.unwrap().unwrap();
            let request: Value = serde_json::from_slice(&frame.payload).unwrap();
            let reply = json!({"id": request["id"], "result": {"targetInfos": []}});
            stream
                .write_all(&encode_frame(0x1, reply.to_string().as_bytes(), false))
                .await
                .unwrap();
        });
        let proxy = format!("http://user:pass@{proxy_address}");
        let env = move |name: &str| (name == "HTTP_PROXY").then(|| proxy.clone());
        let client = CdpClient::connect_with_env(
            "ws://cdp.invalid/devtools/browser/x",
            Duration::from_secs(5),
            &env,
        )
        .await
        .unwrap();
        let result = client
            .request(
                "Target.getTargets",
                json!({}),
                None,
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert!(result["targetInfos"].as_array().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn web_socket_client_calls_and_ignores_events() {
        let (endpoint, server) = fake_ws_server().await;
        let client = CdpClient::connect(&endpoint, Duration::from_secs(5))
            .await
            .unwrap();
        let result = client
            .request(
                "Target.getTargets",
                json!({}),
                None,
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result["targetInfos"][0]["url"], "https://example.com/");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn web_socket_client_attaches_target_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&request);
            let key = text
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_owned())
                    })
                })
                .unwrap();
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept_key(&key)
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            for _ in 0..2 {
                let frame = read_frame(&mut stream).await.unwrap().unwrap();
                let request: Value = serde_json::from_slice(&frame.payload).unwrap();
                let id = request["id"].as_u64().unwrap();
                let reply = if request["method"] == "Target.attachToTarget" {
                    json!({"id": id, "result": {"sessionId": "session-1"}})
                } else {
                    assert_eq!(request["sessionId"], "session-1");
                    json!({"id": id, "result": {"result": {"value": 42}}})
                };
                stream
                    .write_all(&encode_frame(0x1, reply.to_string().as_bytes(), false))
                    .await
                    .unwrap();
            }
        });
        let client = CdpClient::connect(
            &format!("ws://{address}/devtools/browser/test"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let result = client
            .call(
                "Runtime.evaluate",
                json!({"expression": "1+1", "returnByValue": true}),
                Some("target-1"),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result["result"]["value"], 42);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_stops_a_pending_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&request);
            let key = text
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_owned())
                    })
                })
                .unwrap();
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept_key(&key)
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let client = CdpClient::connect(
            &format!("ws://{address}/devtools/browser/test"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let token = CancellationToken::new();
        token.cancel();
        let result = client
            .request(
                "Target.getTargets",
                json!({}),
                None,
                Duration::from_secs(5),
                Some(&token),
            )
            .await;
        assert!(result.unwrap_err().contains("cancelled"));
        server.abort();
    }
}
