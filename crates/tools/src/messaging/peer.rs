//! Peer gateway transport abstraction and HTTP implementation.
//!
//! Upstream `hermes peer dm <peer>[/<agent>]` resolves/creates the peer's canonical Bot Chat
//! session over the peer's stock API server (`GET /api/sessions?title=...`, `POST /api/sessions`,
//! `POST /api/sessions/{id}/chat`) and returns the reply. This module keeps that HTTP client
//! behind the injectable [`PeerTransport`] trait so DM coordination tests can use a deterministic
//! fake peer instead of a network.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::author::TurnAuthor;
use super::failure;
use super::roster::{BOT_CHAT_TITLE, PeerConfig};

pub const DM_TIMEOUT: Duration = Duration::from_secs(600);
pub const LIST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_PROFILE_HANDLE: &str = "hermes";
const UNKNOWN_PROFILE_CODE: &str = "profile_unknown";
const UNKNOWN_PROFILE_ERROR: &str = "Unknown or unconfigured profile";

fn profile_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$").expect("profile regex"))
}

fn peer_name_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").expect("peer name regex"))
}

/// Peer target resolved from the local registry plus its API key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerTarget {
    pub name: String,
    pub url: String,
    pub api_key: String,
}

impl PeerTarget {
    pub fn from_config(peer: &PeerConfig, api_key: impl Into<String>) -> Self {
        Self {
            name: peer.name.clone(),
            url: peer.url.trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
        }
    }
}

/// One peer DM request. `message` already carries the sender attribution prefix.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerDeliveryRequest {
    pub delivery_id: String,
    pub peer_name: String,
    /// `None` addresses the peer's default agent; `Some(name)` addresses `/p/<name>`.
    pub profile: Option<String>,
    pub message: String,
    pub author: Option<TurnAuthor>,
    pub expects_reply: bool,
    pub now: f64,
}

/// Outcome of one peer delivery attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerDeliveryOutcome {
    /// The peer returned a final reply (silence markers are already stripped).
    Settled {
        reply: String,
        session_id: Option<String>,
    },
    /// The peer queued the turn and returned no reply on this call.
    Queued {
        status: String,
        session_id: Option<String>,
        detail: String,
    },
    /// The request was accepted and is still pending on the peer.
    Pending {
        detail: String,
        session_id: Option<String>,
    },
    /// The peer accepted and then reported a failure.
    Failed {
        error: String,
        reason: Option<String>,
    },
    /// The message may or may not have reached the peer's agent.
    Ambiguous { error: String },
}

/// Typed peer transport failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerError {
    InvalidTarget(String),
    UnknownPeer(String),
    MissingKey(String),
    Unreachable(String),
    Rejected { status: Option<u16>, error: String },
    AcceptedPending { session_id: String, detail: String },
    Malformed(String),
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTarget(message)
            | Self::UnknownPeer(message)
            | Self::MissingKey(message)
            | Self::Unreachable(message)
            | Self::Malformed(message) => formatter.write_str(message),
            Self::Rejected { error, .. } => formatter.write_str(error),
            Self::AcceptedPending { detail, .. } => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for PeerError {}

/// Injectable peer gateway transport.
#[async_trait]
pub trait PeerTransport: Send + Sync {
    async fn deliver(
        &self,
        target: &PeerTarget,
        request: PeerDeliveryRequest,
    ) -> Result<PeerDeliveryOutcome, PeerError>;

    /// Optional async run support (upstream `hermes peer run`). Default: fail closed.
    async fn run(
        &self,
        _target: &PeerTarget,
        _request: PeerDeliveryRequest,
    ) -> Result<PeerDeliveryOutcome, PeerError> {
        Err(PeerError::InvalidTarget(
            "asynchronous peer runs are not supported by this transport".to_owned(),
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SessionRow {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

fn parse_error_detail(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
        {
            return message.trim().chars().take(200).collect();
        }
        if let Some(message) = value.get("error").and_then(Value::as_str) {
            return message.trim().chars().take(200).collect();
        }
        if let Some(message) = value.get("detail").and_then(Value::as_str) {
            return message.trim().chars().take(200).collect();
        }
    }
    trimmed
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect()
}

fn peer_rejected(status: u16, body: &str) -> PeerError {
    let detail = parse_error_detail(body);
    PeerError::Rejected {
        status: Some(status),
        error: format!("Peer rejected the request (HTTP {status}): {detail}"),
    }
}

fn profile_unknown(status: u16, body: &str) -> bool {
    if status != 404 {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if let Some(code) = value.get("code").and_then(Value::as_str) {
        return code == UNKNOWN_PROFILE_CODE;
    }
    value.get("error").and_then(Value::as_str) == Some(UNKNOWN_PROFILE_ERROR)
}

/// Normalize a target profile name (lowercase; valid profile id).
pub fn normalize_peer_profile(raw: &str) -> Result<String, PeerError> {
    let profile = raw.trim().to_lowercase();
    if profile.is_empty() || !profile_re().is_match(&profile) {
        return Err(PeerError::InvalidTarget(format!(
            "Invalid agent/profile name: {raw:?}"
        )));
    }
    Ok(profile)
}

/// Parse `<peer>` or `<peer>/<profile>`.
pub fn parse_peer_target(target: &str) -> Result<(String, Option<String>), PeerError> {
    let raw = target.trim();
    let (peer, profile) = raw
        .split_once('/')
        .map_or((raw, None), |(peer, profile)| (peer, Some(profile.trim())));
    let peer = peer.trim().to_lowercase();
    if peer.is_empty() || !peer_name_re().is_match(&peer) {
        return Err(PeerError::InvalidTarget(format!(
            "Invalid peer target: {raw:?}"
        )));
    }
    let profile = match profile.filter(|value| !value.is_empty()) {
        Some(profile) => Some(normalize_peer_profile(profile)?),
        None => None,
    };
    Ok((peer, profile))
}

fn base_url(target: &PeerTarget, profile: Option<&str>) -> String {
    let url = target.url.trim_end_matches('/');
    match profile {
        Some(profile) => format!("{url}/p/{profile}"),
        None => url.to_owned(),
    }
}

/// Strip a trailing intentional silence token (NO_REPLY / [SILENT]) and return empty when the
/// whole reply is silence: the sender never receives a silence marker as prose.
pub fn normalize_peer_reply(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    let bare = text.trim_end_matches(['.', '!']).trim();
    if matches!(bare, "NO_REPLY" | "[SILENT]" | "SILENT") {
        return String::new();
    }
    let mut lines: Vec<&str> = text.lines().collect();
    while let Some(last) = lines.last() {
        let trimmed = last.trim().trim_end_matches(['.', '!']);
        if matches!(trimmed, "NO_REPLY" | "[SILENT]" | "SILENT") {
            lines.pop();
        } else {
            break;
        }
    }
    lines.join("\n").trim().to_owned()
}

/// HTTP peer gateway client over the peer's stock API server.
#[derive(Clone)]
pub struct HttpPeerTransport {
    client: reqwest::Client,
    dm_timeout: Duration,
    list_timeout: Duration,
}

impl Default for HttpPeerTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpPeerTransport {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            dm_timeout: DM_TIMEOUT,
            list_timeout: LIST_TIMEOUT,
        }
    }

    pub fn with_timeouts(mut self, dm_timeout: Duration, list_timeout: Duration) -> Self {
        self.dm_timeout = dm_timeout;
        self.list_timeout = list_timeout;
        self
    }

    async fn send_json(
        &self,
        method: reqwest::Method,
        url: &str,
        key: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<(u16, String), PeerError> {
        let mut request = self
            .client
            .request(method, url)
            .bearer_auth(key)
            .header("User-Agent", "hermes-peer-dm")
            .timeout(timeout);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| PeerError::Unreachable(format!("could not reach peer: {error}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| {
            PeerError::Unreachable(format!("could not read peer response: {error}"))
        })?;
        Ok((status, text))
    }

    async fn find_bot_chat(&self, base: &str, key: &str) -> Result<Option<String>, PeerError> {
        let url = format!("{base}/api/sessions");
        let response = self
            .client
            .get(&url)
            .bearer_auth(key)
            .header("User-Agent", "hermes-peer-dm")
            .query(&[
                ("limit", "200".to_owned()),
                ("title", BOT_CHAT_TITLE.to_owned()),
                ("include_hidden", "1".to_owned()),
            ])
            .timeout(self.list_timeout)
            .send()
            .await
            .map_err(|error| PeerError::Unreachable(format!("could not reach peer: {error}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| {
            PeerError::Unreachable(format!("could not read peer response: {error}"))
        })?;
        if status == 401 || status == 403 || status >= 500 {
            return Err(peer_rejected(status, &text));
        }
        if status != 200 {
            return Err(peer_rejected(status, &text));
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            PeerError::Malformed("Peer returned non-JSON session listing".to_owned())
        })?;
        let items = value
            .get("data")
            .or_else(|| value.get("sessions"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in items {
            let Ok(row) = serde_json::from_value::<SessionRow>(item) else {
                continue;
            };
            if row.title.as_deref().map(str::trim) != Some(BOT_CHAT_TITLE) {
                continue;
            }
            if let Some(id) = row.id.or(row.session_id).filter(|id| !id.is_empty()) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    async fn ensure_bot_chat(&self, base: &str, key: &str) -> Result<String, PeerError> {
        if let Some(existing) = self.find_bot_chat(base, key).await? {
            return Ok(existing);
        }
        let body = json!({"title": BOT_CHAT_TITLE, "source": "bot_peer_dm"});
        let url = format!("{base}/api/sessions");
        let (status, text) = self
            .send_json(
                reqwest::Method::POST,
                &url,
                key,
                Some(&body),
                self.list_timeout,
            )
            .await?;
        if status == 400 {
            let detail = parse_error_detail(&text);
            if detail.to_lowercase().contains("title") {
                return Err(PeerError::Rejected {
                    status: Some(400),
                    error: format!(
                        "Peer already has a '{BOT_CHAT_TITLE}' session but it is hidden and the peer's gateway is too old to expose hidden sessions to this lookup (HTTP 400: {detail}). Update the peer's hermes-agent, or unhide the session there: PATCH /api/sessions/<id> {{\"hidden\": false}}."
                    ),
                });
            }
        }
        if !(200..300).contains(&status) {
            return Err(peer_rejected(status, &text));
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            PeerError::Malformed("Peer returned non-JSON session creation response".to_owned())
        })?;
        let session = value.get("session").unwrap_or(&value);
        let id = session
            .get("id")
            .or_else(|| session.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            return Err(PeerError::Malformed(
                "Peer did not return a session id for the new Bot Chat".to_owned(),
            ));
        }
        Ok(id)
    }

    async fn resolve_base(
        &self,
        target: &PeerTarget,
        profile: Option<&str>,
    ) -> Result<String, PeerError> {
        let base = base_url(target, profile);
        if profile != Some(DEFAULT_PROFILE_HANDLE) {
            return Ok(base);
        }
        let health = format!("{base}/health");
        match self
            .send_json(
                reqwest::Method::GET,
                &health,
                &target.api_key,
                None,
                self.list_timeout,
            )
            .await
        {
            Ok((status, body)) if profile_unknown(status, &body) => Err(PeerError::Rejected {
                status: Some(404),
                error: format!(
                    "Peer '{}' answered that it serves no '{}' profile. That answer is ambiguous: an up-to-date gateway gives it when it does not serve its default profile, and an older one also when it has a '{}' profile it does not serve. If the peer serves its default profile, address that bot as {}/default.",
                    target.name, DEFAULT_PROFILE_HANDLE, DEFAULT_PROFILE_HANDLE, target.name
                ),
            }),
            Ok((status, _)) if status == 401 || status == 403 => Err(PeerError::Rejected {
                status: Some(status),
                error: format!(
                    "Peer '{}' rejected the request (HTTP {status}): this peer's API server refused the configured key.",
                    target.name
                ),
            }),
            Ok(_) | Err(PeerError::Unreachable(_)) => Ok(base),
            Err(error) => Err(error),
        }
    }
}

#[async_trait]
impl PeerTransport for HttpPeerTransport {
    async fn deliver(
        &self,
        target: &PeerTarget,
        request: PeerDeliveryRequest,
    ) -> Result<PeerDeliveryOutcome, PeerError> {
        if target.api_key.trim().is_empty() {
            return Err(PeerError::MissingKey(format!(
                "No API key for peer '{}'. Set it: hermes peer add {} --url <url> --key <key>.",
                target.name, target.name
            )));
        }
        let (peer_name, profile) = match request.profile.as_deref() {
            Some(profile) => (
                request.peer_name.trim().to_lowercase(),
                Some(normalize_peer_profile(profile)?),
            ),
            None => (request.peer_name.trim().to_lowercase(), None),
        };
        let base = self.resolve_base(target, profile.as_deref()).await?;
        let session_id = self.ensure_bot_chat(&base, &target.api_key).await?;
        let mut body = serde_json::Map::new();
        body.insert("message".to_owned(), json!(request.message));
        if let Some(author) = request.author.as_ref() {
            body.insert("author".to_owned(), super::author::author_json(author));
        }
        let url = format!("{base}/api/sessions/{}/chat", urlencoding(&session_id));
        let response = self
            .client
            .post(&url)
            .bearer_auth(&target.api_key)
            .header("User-Agent", "hermes-peer-dm")
            .timeout(self.dm_timeout)
            .json(&Value::Object(body))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Err(PeerError::AcceptedPending {
                    session_id: session_id.clone(),
                    detail: format!(
                        "Peer '{peer_name}' accepted the message but its turn is still running after {}s: the message is already in its Bot Chat (session {session_id}) and will be answered there. The reply cannot come back on this call. Do NOT resend.",
                        self.dm_timeout.as_secs()
                    ),
                });
            }
            Err(error) => {
                return Err(PeerError::Unreachable(format!(
                    "could not reach peer '{peer_name}': {error}"
                )));
            }
        };
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| {
            PeerError::Unreachable(format!("could not read peer response: {error}"))
        })?;
        if !(200..300).contains(&status) {
            return Err(peer_rejected(status, &text));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|_| PeerError::Malformed("Peer returned non-JSON response".to_owned()))?;
        if value.get("object").and_then(Value::as_str) == Some("hermes.session.chat.queued") {
            let queued_session = value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or(session_id);
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("queued")
                .to_owned();
            let delivery_id = value
                .get("delivery_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let detail = match delivery_id {
                Some(id) => format!(
                    "Peer '{peer_name}' has its Bot Chat open, so the message went into that chat (session {queued_session}, delivery {id}) and is answered there. The reply cannot come back on this call. Do NOT resend."
                ),
                None => format!(
                    "Peer '{peer_name}' has its Bot Chat open, so the message went into that chat (session {queued_session}) and is answered there. The reply cannot come back on this call. Do NOT resend."
                ),
            };
            return Ok(PeerDeliveryOutcome::Queued {
                status,
                session_id: Some(queued_session),
                detail,
            });
        }
        let reply_raw = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .or_else(|| value.get("reply").and_then(Value::as_str))
            .unwrap_or_default();
        let reply = normalize_peer_reply(reply_raw);
        Ok(PeerDeliveryOutcome::Settled {
            reply,
            session_id: value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(Some(session_id)),
        })
    }
}

fn urlencoding(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Resolve a peer API key from the sender profile `.env`, falling back to the install-root `.env`.
pub fn resolve_peer_api_key(
    peer: &PeerConfig,
    sender_profile_home: &Path,
    install_root: &Path,
) -> Option<String> {
    let lookup = |name: &str| std::env::var(name).ok();
    let sender_env = hermes_config::credentials::ProfileEnv::load(sender_profile_home);
    if let Some(value) = sender_env
        .resolve(&peer.key_env, lookup)
        .filter(|value| !value.trim().is_empty())
    {
        return Some(value);
    }
    if sender_profile_home != install_root {
        let root_env = hermes_config::credentials::ProfileEnv::load(install_root);
        if let Some(value) = root_env
            .resolve(&peer.key_env, lookup)
            .filter(|value| !value.trim().is_empty())
        {
            return Some(value);
        }
    }
    None
}

/// The failure reason for a peer transport error.
pub fn peer_error_reason(error: &PeerError) -> &'static str {
    match error {
        PeerError::Unreachable(_) => failure::RUNTIME_OFFLINE,
        PeerError::Rejected { error, .. } => failure::classify_agent_error(error),
        PeerError::AcceptedPending { .. }
        | PeerError::UnknownPeer(_)
        | PeerError::MissingKey(_) => failure::UNKNOWN,
        PeerError::InvalidTarget(_) | PeerError::Malformed(_) => failure::UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_parsing_and_profile_normalization() {
        assert_eq!(
            parse_peer_target("spark/researcher").unwrap(),
            ("spark".to_owned(), Some("researcher".to_owned()))
        );
        assert_eq!(
            parse_peer_target("spark").unwrap(),
            ("spark".to_owned(), None)
        );
        assert_eq!(
            parse_peer_target("spark/Researcher").unwrap(),
            ("spark".to_owned(), Some("researcher".to_owned()))
        );
        assert!(matches!(
            parse_peer_target("Bad Name").unwrap_err(),
            PeerError::InvalidTarget(_)
        ));
        assert!(matches!(
            parse_peer_target("spark/../evil").unwrap_err(),
            PeerError::InvalidTarget(_)
        ));
    }

    #[test]
    fn silence_markers_are_stripped() {
        assert_eq!(normalize_peer_reply("NO_REPLY"), "");
        assert_eq!(normalize_peer_reply("[SILENT]."), "");
        assert_eq!(normalize_peer_reply("hello\nNO_REPLY"), "hello");
        assert_eq!(normalize_peer_reply("  a real answer  "), "a real answer");
    }
}
