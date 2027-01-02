//! Generic webhook platform adapter, ported from upstream
//! `gateway/platforms/webhook.py` (with `webhook_filters`, `webhook_coalesce` and
//! `webhook_mcp_events`).
//!
//! Inbound is an authenticated HTTP listener: HMAC signatures (GitHub, GitLab, Linear, Svix /
//! Standard Webhooks and timestamp-bound generic V2), body caps before parsing, per-route rate
//! limiting and idempotency, event filtering, declarative route filters, prompt rendering,
//! optional per-route coalescing, direct delivery (`deliver_only`) and an opaque per-delivery
//! session chat id whose responses route back through `send()` to the configured destination.
//! Dynamic subscriptions from `webhook_subscriptions.json` reload on every request. MCP event
//! control envelopes (verification / terminated / gap) are handled without an agent run.
//! Deliveries routed to a `gateway.parked` profile answer retryable 503 before recording; durable
//! admission receipts carry per-run generations with stale recovery at startup.

pub mod coalesce;
pub mod cron;
pub mod delivery;
pub mod filters;
pub mod mirror;
pub mod outbound;
pub mod outbound_runtime;
pub mod scripts;
pub mod subscriptions;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use crate::authz::AuthzNames;
use crate::codec::{base64_url_safe_no_pad, constant_time_eq, hex, hmac_sha256};
use crate::messaging::GatewayMessenger;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};
use hermes_tools::messaging::PlatformMessenger;

use coalesce::{CoalesceStore, Coalescer, SettledEvent, StoredPending};
use cron::{CronTriggerFn, CronTriggerOutcome, CronTriggerRequest};
use delivery::{DeliveryDestination, GhCommentRequest, GhRunner};
use filters::{
    apply_route_skills, render_delivery_extra, render_prompt, route_filters_match,
    validate_coalesce_config,
};
use scripts::ScriptOutcome;

pub use outbound::{
    DeliveryOutcome, OutboundDelivery, OutboundWebhookDispatcher, OutboundWebhookTarget,
    build_delivery, deliver_with_client, flush_registered, iter_configured_targets,
    iter_profile_targets, safe_mode_enabled, serialize_payload,
};
pub use outbound_runtime::{OutboundWebhookHooks, flush_process_queue};

pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PORT: u16 = 8644;
pub const INSECURE_NO_AUTH: &str = "INSECURE_NO_AUTH";
pub const DEFAULT_MAX_BODY_BYTES: usize = 1_048_576;
pub const DEFAULT_RATE_LIMIT: usize = 30;
pub const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = scripts::DEFAULT_SCRIPT_TIMEOUT_SECONDS;
pub const RATE_WINDOW_SECONDS: u64 = 60;
pub const IDEMPOTENCY_TTL_SECONDS: f64 = 3600.0;
pub const WEBHOOK_REPLAY_WINDOW_SECONDS: f64 = 300.0;
const DYNAMIC_ROUTES_FILENAME: &str = "webhook_subscriptions.json";
const MCP_STATE_FILENAME: &str = "mcp_event_subscriptions.json";
const MAX_CHALLENGE_CHARS: usize = 512;
const MAX_EVENT_DATA_CHARS: usize = 32_000;

const BUILTIN_DELIVER_PLATFORMS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "signal",
    "sms",
    "whatsapp",
    "whatsapp_cloud",
    "matrix",
    "mattermost",
    "email",
    "bluebubbles",
    "qqbot",
    "api_server",
    "teams",
    "irc",
    "google_chat",
    "ntfy",
    "line",
    "simplex",
    "buzz",
    "photon",
    "raft",
    "a2a",
    "msgraph_webhook",
];

/// Platforms that left core for a catalog plugin (upstream `LEFT_CORE`): a saved route keeps
/// loading so a secondary profile's plugin can serve it once installed.
const LEFT_CORE_DELIVER_PLATFORMS: &[&str] = &[
    "dingtalk",
    "feishu",
    "homeassistant",
    "qqbot",
    "wecom",
    "wecom_callback",
    "weixin",
    "yuanbao",
];

pub fn is_known_delivery_target(target: &str) -> bool {
    matches!(target, "log" | "github_comment")
        || BUILTIN_DELIVER_PLATFORMS.contains(&target)
        || LEFT_CORE_DELIVER_PLATFORMS.contains(&target)
}

fn usable_secret(secret: Option<&Value>) -> bool {
    matches!(secret, Some(Value::String(text)) if !text.trim().is_empty())
}

fn route_secret<'a>(route: &'a Value, global: &'a str) -> Option<&'a str> {
    match route.get("secret") {
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => None,
        None => Some(global),
    }
}

fn signature_pin_error(route: &Value) -> Option<String> {
    let pin = route.get("signature")?;
    if pin.is_null() {
        return None;
    }
    match pin.as_str() {
        Some("generic" | "github" | "gitlab" | "linear") => None,
        _ => Some(format!(
            "route has invalid signature pin {pin}; expected one of generic, github, gitlab, linear"
        )),
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "ip6-localhost" | "ip6-loopback"
    )
}

fn route_string<'a>(route: &'a Value, key: &str) -> Option<&'a str> {
    route.get(key).and_then(Value::as_str)
}

fn route_bool(route: &Value, key: &str, default: bool) -> bool {
    match route.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn validate_route(
    name: &str,
    route: &Value,
    global_secret: &str,
    host: &str,
) -> Result<(), String> {
    let secret = route_secret(route, global_secret);
    if !usable_secret(secret.map(|s| Value::String(s.to_owned())).as_ref()) {
        return Err(format!(
            "[webhook] Route '{name}' HMAC secret is missing, blank, or not a string. Set 'secret' on the route or globally. For testing without auth, set secret to '{INSECURE_NO_AUTH}'."
        ));
    }
    let secret = secret.unwrap_or_default();
    if secret == INSECURE_NO_AUTH && !is_loopback_host(host) {
        return Err(format!(
            "[webhook] Route '{name}' uses INSECURE_NO_AUTH secret but is bound to non-loopback host '{host}'. Refusing to start."
        ));
    }
    if let Some(error) = signature_pin_error(route) {
        return Err(format!("[webhook] Route '{name}' {error}."));
    }
    if route_bool(route, "deliver_only", false) {
        let deliver = route_string(route, "deliver").unwrap_or("log");
        if deliver.is_empty() || deliver == "log" {
            return Err(format!(
                "[webhook] Route '{name}' has deliver_only=true but deliver is '{deliver}'. Direct delivery requires a real target."
            ));
        }
        if route.get("cron_job").is_some_and(|value| match value {
            Value::String(text) => !text.trim().is_empty(),
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Value::Bool(flag) => *flag,
            _ => false,
        }) {
            return Err(format!(
                "[webhook] Route '{name}' sets both deliver_only and cron_job. They are mutually exclusive."
            ));
        }
    }
    let deliver = route_string(route, "deliver").unwrap_or("log");
    if !is_known_delivery_target(deliver) {
        return Err(format!(
            "[webhook] Route '{name}' has unknown delivery target '{deliver}'."
        ));
    }
    validate_coalesce_config(name, route)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    /// Empty or `0.0.0.0` binds all interfaces (upstream `DEFAULT_HOST = None`).
    pub host: String,
    pub port: u16,
    pub secret: String,
    pub routes: BTreeMap<String, Value>,
    pub rate_limit: usize,
    pub max_body_bytes: usize,
    pub script_timeout_seconds: u64,
    pub profile_root: Option<PathBuf>,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            secret: String::new(),
            routes: BTreeMap::new(),
            rate_limit: DEFAULT_RATE_LIMIT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            script_timeout_seconds: DEFAULT_SCRIPT_TIMEOUT_SECONDS,
            profile_root: None,
        }
    }
}

fn extra_string(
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

impl WebhookConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let host = extra_string(extra, "host", "WEBHOOK_HOST", env)
            .unwrap_or_else(|| defaults.host.clone());
        let port = extra_string(extra, "port", "WEBHOOK_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let secret = extra_string(extra, "secret", "WEBHOOK_SECRET", env).unwrap_or_default();
        let rate_limit = extra_string(extra, "rate_limit", "WEBHOOK_RATE_LIMIT", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.rate_limit);
        let max_body_bytes = extra_string(extra, "max_body_bytes", "WEBHOOK_MAX_BODY_BYTES", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.max_body_bytes)
            .max(1);
        let script_timeout_seconds = extra_string(
            extra,
            "script_timeout_seconds",
            "WEBHOOK_SCRIPT_TIMEOUT_SECONDS",
            env,
        )
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(defaults.script_timeout_seconds)
        .max(1);
        let routes = extra
            .get("routes")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter(|(_, value)| value.is_object())
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let profile_root = extra
            .get("profile_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        Self {
            host,
            port,
            secret,
            routes,
            rate_limit,
            max_body_bytes,
            script_timeout_seconds,
            profile_root,
        }
    }
}

/// Stale non-terminal admission receipts older than this are recovered at adapter startup
/// (provider retry is allowed again).
pub const RECEIPT_RECOVERY_STALE_SECONDS: f64 = 1800.0;

#[derive(Debug, Clone)]
struct DeliveryInfo {
    destination: DeliveryDestination,
    created_at: Instant,
    profile: Option<String>,
    receipt_identity: String,
    generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStatKey {
    len: u64,
    modified_nanos: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: i64,
}

fn metadata_stat_key(metadata: &std::fs::Metadata) -> FileStatKey {
    let modified_nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileStatKey {
            len: metadata.len(),
            modified_nanos,
            dev: metadata.dev(),
            ino: metadata.ino(),
            ctime_secs: metadata.ctime(),
            ctime_nanos: metadata.ctime_nsec(),
        }
    }
    #[cfg(not(unix))]
    {
        FileStatKey {
            len: metadata.len(),
            modified_nanos,
        }
    }
}

fn stat_key_for(path: &Path) -> std::io::Result<FileStatKey> {
    std::fs::metadata(path).map(|metadata| metadata_stat_key(&metadata))
}

#[derive(Debug, Default)]
struct DynamicCache {
    stat: Option<FileStatKey>,
    routes: BTreeMap<String, Value>,
}

fn resolve_profile_root(base: &Path, profile: Option<&str>) -> PathBuf {
    let Some(name) = profile
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "default")
    else {
        return base.to_path_buf();
    };
    if base.file_name().and_then(|value| value.to_str()) == Some(name)
        && base
            .parent()
            .and_then(Path::file_name)
            .and_then(|value| value.to_str())
            == Some("profiles")
    {
        return base.to_path_buf();
    }
    let state_root = base
        .parent()
        .filter(|parent| parent.file_name().and_then(|value| value.to_str()) == Some("profiles"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| base.to_path_buf());
    state_root.join("profiles").join(name)
}

/// Persist coalescer windows in the base profile's webhook state ledger. Events for routed
/// profiles still carry their profile name in the serialized snapshot so dispatch stays scoped.
struct LedgerCoalesceStore {
    root: PathBuf,
}

impl CoalesceStore for LedgerCoalesceStore {
    fn save(&self, group_key: &str, event: &SettledEvent, settle_at: f64, updated_at: f64) {
        let Ok(event_json) = serde_json::to_string(event) else {
            return;
        };
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(&self.root);
        if let Err(error) = ledger.save_coalesce(group_key, &event_json, settle_at, updated_at) {
            eprintln!("[webhook] coalescer persistence save failed: {error}");
        }
    }

    fn remove(&self, group_key: &str) {
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(&self.root);
        if let Err(error) = ledger.remove_coalesce(group_key) {
            eprintln!("[webhook] coalescer persistence remove failed: {error}");
        }
    }

    fn load(&self) -> Vec<StoredPending> {
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(&self.root);
        match ledger.load_coalesce() {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|row| {
                    let event: SettledEvent = serde_json::from_str(&row.event_json).ok()?;
                    Some(StoredPending {
                        group_key: row.group_key,
                        event,
                        settle_at: row.settle_at,
                        updated_at: row.updated_at,
                    })
                })
                .collect(),
            Err(error) => {
                eprintln!("[webhook] coalescer persistence load failed: {error}");
                Vec::new()
            }
        }
    }
}

struct Inner {
    config: WebhookConfig,
    dynamic: Mutex<DynamicCache>,
    seen: Mutex<HashMap<String, Instant>>,
    rate: Mutex<HashMap<String, VecDeque<Instant>>>,
    delivery_info: Mutex<HashMap<String, DeliveryInfo>>,
    messenger: Mutex<Option<Arc<GatewayMessenger>>>,
    gh_runner: Mutex<Option<GhRunner>>,
    cron_trigger: Mutex<Option<CronTriggerFn>>,
    inbound: Mutex<Option<InboundSender>>,
    coalescer: OnceLock<Coalescer>,
    connected: Mutex<bool>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
}

pub struct WebhookPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<tokio::net::TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<tokio_util::sync::CancellationToken>>,
}

#[derive(Clone)]
struct WebhookAppState {
    inner: Arc<Inner>,
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, axum::Json(value)).into_response()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({"error": message}))
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

fn delivery_id_from_headers(headers: &HeaderMap) -> String {
    for name in ["X-GitHub-Delivery", "svix-id", "webhook-id", "X-Request-ID"] {
        let value = header_str(headers, name).trim();
        if !value.is_empty() {
            return value.to_owned();
        }
    }
    uuid::Uuid::new_v4().simple().to_string()
}

fn parse_body(raw: &[u8]) -> Option<Value> {
    if let Ok(value) = serde_json::from_slice::<Value>(raw) {
        return Some(value);
    }
    let text = std::str::from_utf8(raw).ok()?;
    let pairs = crate::codec::parse_form(text);
    if pairs.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    for (key, value) in pairs {
        map.insert(key, Value::String(value));
    }
    Some(Value::Object(map))
}

fn dispatchable_target(route: &Value) -> bool {
    match route.get("deliver") {
        None => is_known_delivery_target("log"),
        Some(Value::String(target)) => is_known_delivery_target(target),
        Some(_) => false,
    }
}

fn route_cron_job(route: &Value) -> Option<String> {
    match route.get("cron_job")? {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn mcp_event_block(route: &Value) -> Option<&Value> {
    route.get("mcp_event").filter(|value| value.is_object())
}

fn mcp_event_delivery_id(route: &Value, payload: &Value) -> Option<String> {
    mcp_event_block(route)?;
    let event_id = payload.get("eventId")?.as_str()?;
    (!event_id.is_empty()).then(|| format!("mcp-event:{event_id}"))
}

fn render_mcp_event_prompt(
    route: &Value,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> Option<String> {
    mcp_event_block(route)?;
    let template = route_string(route, "prompt")?;
    if !template.contains("{data}") {
        return None;
    }
    let mut data = serde_json::to_string_pretty(payload.get("data").unwrap_or(&Value::Null))
        .unwrap_or_default();
    if data.chars().count() > MAX_EVENT_DATA_CHARS {
        let head: String = data.chars().take(MAX_EVENT_DATA_CHARS).collect();
        data = format!(
            "{head}\n[truncated: the first {MAX_EVENT_DATA_CHARS} of {} characters]",
            data.chars().count()
        );
    }
    let rendered: Vec<String> = template
        .split("{data}")
        .map(|part| {
            if part.is_empty() {
                String::new()
            } else {
                render_prompt(part, payload, event_type, route_name)
            }
        })
        .collect();
    Some(rendered.join(&data))
}

/// Verify a webhook signature for one secret/pin. Exposed for tests and route validation.
pub fn validate_signature(
    headers: &HeaderMap,
    body: &[u8],
    secret: &str,
    scheme: Option<&str>,
    route_name: &str,
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let svix = {
        let direct = [
            header_str(headers, "svix-id"),
            header_str(headers, "svix-timestamp"),
            header_str(headers, "svix-signature"),
        ];
        if direct.iter().any(|value| !value.is_empty()) {
            direct
        } else if !header_str(headers, "webhook-signature").is_empty() {
            // GitLab sends webhook-id/webhook-timestamp on every delivery; only the signature
            // header commits a request to Standard Webhooks.
            [
                header_str(headers, "webhook-id"),
                header_str(headers, "webhook-timestamp"),
                header_str(headers, "webhook-signature"),
            ]
        } else {
            ["", "", ""]
        }
    };
    let v2 = header_str(headers, "X-Webhook-Signature-V2");
    let v1 = header_str(headers, "X-Webhook-Signature");
    let github = header_str(headers, "X-Hub-Signature-256");
    let gitlab = header_str(headers, "X-Gitlab-Token");
    let linear = header_str(headers, "linear-signature");
    let family = if svix.iter().any(|value| !value.is_empty()) {
        "standard"
    } else if !linear.is_empty() {
        "linear"
    } else if !github.is_empty() {
        "github"
    } else if !gitlab.is_empty() {
        "gitlab"
    } else if !v2.is_empty() {
        "v2"
    } else if !v1.is_empty() {
        "v1"
    } else {
        return false;
    };
    if family == "v1" {
        let _ = route_name;
        return false;
    }
    let allowed = match scheme {
        None => true,
        Some("generic") => matches!(family, "v2" | "standard"),
        Some("github") => family == "github",
        Some("gitlab") => matches!(family, "gitlab" | "standard"),
        Some("linear") => family == "linear",
        Some(_) => false,
    };
    if !allowed {
        return false;
    }
    match family {
        "standard" => validate_svix(body, secret, &svix),
        "linear" => constant_time_eq(
            linear.as_bytes(),
            hex(&hmac_sha256(secret.as_bytes(), body)).as_bytes(),
        ),
        "github" => {
            let expected = format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body)));
            constant_time_eq(github.as_bytes(), expected.as_bytes())
        }
        "gitlab" => constant_time_eq(gitlab.as_bytes(), secret.as_bytes()),
        "v2" => {
            let timestamp = header_str(headers, "X-Webhook-Timestamp");
            if timestamp.is_empty() || !timestamp_fresh(timestamp) {
                return false;
            }
            let mut signed = timestamp.as_bytes().to_vec();
            signed.push(b'.');
            signed.extend_from_slice(body);
            let expected = hex(&hmac_sha256(secret.as_bytes(), &signed));
            constant_time_eq(v2.as_bytes(), expected.as_bytes())
        }
        _ => false,
    }
}

fn timestamp_fresh(raw: &str) -> bool {
    let Ok(seconds) = raw.trim().parse::<i64>() else {
        return false;
    };
    (now_epoch() - seconds as f64).abs() <= WEBHOOK_REPLAY_WINDOW_SECONDS
}

fn validate_svix(body: &[u8], secret: &str, headers: &[&str; 3]) -> bool {
    let (msg_id, timestamp, signature_header) = (headers[0], headers[1], headers[2]);
    if msg_id.is_empty()
        || timestamp.is_empty()
        || signature_header.is_empty()
        || !timestamp_fresh(timestamp)
    {
        return false;
    }
    let key = if let Some(rest) = secret.strip_prefix("whsec_") {
        let Ok(decoded) = crate::codec::base64_decode(rest) else {
            return false;
        };
        if decoded
            .iter()
            .all(|byte| byte.is_ascii_whitespace() || *byte == 0)
        {
            return false;
        }
        decoded
    } else {
        secret.as_bytes().to_vec()
    };
    let mut signed = msg_id.as_bytes().to_vec();
    signed.push(b'.');
    signed.extend_from_slice(timestamp.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    let expected = crate::codec::base64_encode(&hmac_sha256(&key, &signed));
    signature_header.split_whitespace().any(|part| {
        let Some((version, signature)) = part.split_once(',') else {
            return false;
        };
        version == "v1" && constant_time_eq(signature.as_bytes(), expected.as_bytes())
    })
}

impl Inner {
    fn profile_root(&self) -> Option<&Path> {
        self.config.profile_root.as_deref()
    }

    /// Resolve the profile home a delivery/script/tool executes in. Bare/default routes use the
    /// launch profile home; `/p/<profile>/` routes resolve to that named profile's directory
    /// under the state root (matching `hermes_cli.profiles.get_profile_dir`).
    fn profile_root_for(&self, profile: Option<&str>) -> Option<PathBuf> {
        self.profile_root()
            .map(|base| resolve_profile_root(base, profile))
    }

    fn reload_dynamic_routes(&self) {
        let Some(root) = self.profile_root() else {
            return;
        };
        let path = root.join(DYNAMIC_ROUTES_FILENAME);
        let stat = match stat_key_for(&path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut cache = self
                    .dynamic
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if cache.stat.is_some() || !cache.routes.is_empty() {
                    cache.routes.clear();
                    cache.stat = None;
                }
                return;
            }
            Err(error) => {
                eprintln!("[webhook] Failed to stat dynamic routes: {error}");
                return;
            }
        };
        {
            let cache = self
                .dynamic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.stat.as_ref() == Some(&stat) {
                return;
            }
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let parsed = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'));
        let entries = match parsed {
            Ok(Value::Object(entries)) => entries,
            Ok(_) => {
                // Keep the last good snapshot and remember this version so it is parsed once.
                self.dynamic
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .stat = Some(stat);
                return;
            }
            Err(error) => {
                eprintln!("[webhook] Failed to parse dynamic routes: {error}");
                self.dynamic
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .stat = Some(stat);
                return;
            }
        };
        let mut allowed = BTreeMap::new();
        for (name, route) in entries {
            if self.config.routes.contains_key(&name) || !route.is_object() {
                continue;
            }
            let global = self.config.secret.clone();
            let effective_ok = match route.get("secret") {
                Some(Value::String(text)) => !text.trim().is_empty(),
                Some(_) => false,
                None => !global.trim().is_empty(),
            };
            if !effective_ok {
                eprintln!(
                    "[webhook] Dynamic route '{name}' skipped: secret is missing, blank, or not a string"
                );
                continue;
            }
            let secret = route_secret(&route, &global).unwrap_or_default();
            if secret == INSECURE_NO_AUTH && !is_loopback_host(&self.config.host) {
                eprintln!(
                    "[webhook] Dynamic route '{name}' skipped: INSECURE_NO_AUTH is only allowed on loopback hosts"
                );
                continue;
            }
            if signature_pin_error(&route).is_some()
                || !dispatchable_target(&route)
                || validate_coalesce_config(&name, &route).is_err()
            {
                continue;
            }
            allowed.insert(name, route);
        }
        let mut cache = self
            .dynamic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.routes = allowed;
        cache.stat = Some(stat);
    }

    fn route(&self, name: &str) -> Option<Value> {
        self.reload_dynamic_routes();
        self.config.routes.get(name).cloned().or_else(|| {
            self.dynamic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .routes
                .get(name)
                .cloned()
        })
    }

    fn record_rate_limit_hit(&self, route_name: &str, now: Instant, profile: Option<&str>) -> bool {
        if let Some(root) = self.profile_root_for(profile) {
            let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
            match ledger.record_rate_hit(
                route_name,
                now_epoch(),
                RATE_WINDOW_SECONDS as f64,
                self.config.rate_limit,
            ) {
                Ok(allowed) => return allowed,
                Err(error) => {
                    eprintln!("[webhook] durable rate-limit ledger unavailable: {error}");
                }
            }
        }
        let mut windows = self
            .rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = windows.entry(route_name.to_owned()).or_default();
        let cutoff = now
            .checked_sub(Duration::from_secs(RATE_WINDOW_SECONDS))
            .unwrap_or(now);
        while window.front().is_some_and(|instant| *instant < cutoff) {
            window.pop_front();
        }
        if window.len() >= self.config.rate_limit {
            return false;
        }
        window.push_back(now);
        true
    }

    fn record_receipt(
        &self,
        profile: Option<&str>,
        route_name: &str,
        delivery_id: &str,
        status: &str,
    ) {
        let Some(root) = self.profile_root_for(profile) else {
            return;
        };
        let identity = format!(
            "{}|{}|{}",
            profile.unwrap_or("default"),
            route_name,
            delivery_id
        );
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
        if let Err(error) = ledger.record_receipt(
            &identity,
            route_name,
            profile,
            delivery_id,
            status,
            now_epoch(),
            IDEMPOTENCY_TTL_SECONDS,
        ) {
            eprintln!("[webhook] durable admission receipt failed: {error}");
        }
    }

    fn update_receipt(
        &self,
        profile: Option<&str>,
        route_name: &str,
        delivery_id: &str,
        status: &str,
    ) {
        let Some(root) = self.profile_root_for(profile) else {
            return;
        };
        let identity = format!(
            "{}|{}|{}",
            profile.unwrap_or("default"),
            route_name,
            delivery_id
        );
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
        if let Err(error) = ledger.update_receipt_status(&identity, status, now_epoch()) {
            eprintln!("[webhook] durable admission receipt update failed: {error}");
        }
    }

    fn record_delivery_id(&self, identity: &str, profile: Option<&str>, now: Instant) -> bool {
        if let Some(root) = self.profile_root_for(profile) {
            let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
            match ledger.record_delivery(identity, now_epoch(), IDEMPOTENCY_TTL_SECONDS) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    eprintln!("[webhook] durable delivery ledger unavailable: {error}");
                }
            }
        }
        self.remember_delivery_id(identity, now)
    }

    /// Atomically claim an agent-route delivery in the durable webhook ledger before admitting
    /// it; falls back to the in-memory guard when the durable ledger is unavailable.
    fn claim_admission(
        &self,
        identity: &str,
        profile: Option<&str>,
        route_name: &str,
        delivery_id: &str,
        now: Instant,
    ) -> bool {
        if let Some(root) = self.profile_root_for(profile) {
            let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
            match ledger.claim_admission(
                identity,
                route_name,
                profile,
                delivery_id,
                now_epoch(),
                IDEMPOTENCY_TTL_SECONDS,
            ) {
                Ok(hermes_sqlite::WebhookAdmissionClaim::Claimed) => {}
                Ok(hermes_sqlite::WebhookAdmissionClaim::Duplicate) => return false,
                Err(error) => {
                    eprintln!("[webhook] durable admission ledger unavailable: {error}");
                }
            }
        }
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(seen_at) = seen.get(identity)
            && now.duration_since(*seen_at).as_secs_f64() < IDEMPOTENCY_TTL_SECONDS
        {
            return false;
        }
        seen.insert(identity.to_owned(), now);
        drop(seen);
        true
    }

    fn remember_delivery_id(&self, identity: &str, now: Instant) -> bool {
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(seen_at) = seen.get(identity) {
            if now.duration_since(*seen_at).as_secs_f64() < IDEMPOTENCY_TTL_SECONDS {
                return false;
            }
            seen.remove(identity);
        }
        seen.insert(identity.to_owned(), now);
        if seen.len() > self.config.rate_limit.saturating_mul(2).max(128) {
            let ttl = Duration::from_secs_f64(IDEMPOTENCY_TTL_SECONDS);
            seen.retain(|_, seen_at| now.duration_since(*seen_at) < ttl);
        }
        true
    }

    fn receipt_generation(
        &self,
        profile: Option<&str>,
        route_name: &str,
        delivery_id: &str,
    ) -> i64 {
        let Some(root) = self.profile_root_for(profile) else {
            return 1;
        };
        let identity = format!(
            "{}|{}|{}",
            profile.unwrap_or("default"),
            route_name,
            delivery_id
        );
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
        ledger
            .receipt(&identity)
            .ok()
            .flatten()
            .map_or(1, |receipt| receipt.generation)
    }

    fn finalize_delivery_receipt(&self, info: &DeliveryInfo, status: &str) {
        let Some(root) = self.profile_root_for(info.profile.as_deref()) else {
            return;
        };
        let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
        match ledger.finalize_receipt(&info.receipt_identity, info.generation, status, now_epoch())
        {
            Ok(true) | Ok(false) => {}
            Err(error) => {
                eprintln!("[webhook] durable admission receipt finalization failed: {error}");
            }
        }
    }

    fn release_delivery_id_for(&self, identity: &str, profile: Option<&str>) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(identity);
        if let Some(root) = self.profile_root_for(profile) {
            let ledger = hermes_sqlite::SqliteWebhookLedger::open(root);
            if let Err(error) = ledger.release_delivery(identity) {
                eprintln!("[webhook] durable delivery ledger release failed: {error}");
            }
        }
    }

    #[allow(dead_code)]
    fn release_delivery_id(&self, identity: &str) {
        let profile = identity
            .split('|')
            .next()
            .filter(|profile| !profile.is_empty() && *profile != "default");
        self.release_delivery_id_for(identity, profile);
    }

    fn prune_delivery_info(&self, now: Instant) {
        let mut info = self
            .delivery_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if info.len() <= 1024 {
            return;
        }
        let ttl = Duration::from_secs_f64(IDEMPOTENCY_TTL_SECONDS);
        info.retain(|_, entry| now.duration_since(entry.created_at) < ttl);
    }

    fn home_channel(
        &self,
        root: Option<&Path>,
        platform: &str,
    ) -> Option<crate::settings::HomeChannel> {
        let root = root.or_else(|| self.profile_root())?;
        let env = |name: &str| hermes_config::credentials::get(name);
        let settings = crate::settings::GatewaySettings::load(root, &env).ok()?;
        settings.home_channel(platform)
    }

    async fn deliver_github_comment(
        &self,
        destination: &DeliveryDestination,
        content: &str,
    ) -> SendResult {
        let target = match delivery::validate_github_comment(&destination.deliver_extra) {
            Ok(target) => target,
            Err(error) => {
                eprintln!("[webhook] github_comment delivery rejected: {error}");
                return SendResult::failed(error, SendErrorKind::BadFormat);
            }
        };
        let profile_root = self.profile_root_for(destination.profile.as_deref());
        let (strip_inherited_github_tokens, github_env) = delivery::resolve_profile_github_env(
            profile_root.as_deref(),
            destination.profile.as_deref(),
        );
        let request = GhCommentRequest {
            repo: target.repo.clone(),
            pr_number: target.pr_number,
            body: content.to_owned(),
            profile: destination.profile.clone(),
            strip_inherited_github_tokens,
            github_env,
        };
        let runner = self
            .gh_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(delivery::default_gh_runner);
        let result = runner(request).await;
        if result.success {
            eprintln!(
                "[webhook] Posted comment on {}#{}",
                target.repo, target.pr_number
            );
        } else {
            eprintln!(
                "[webhook] github_comment delivery failed: {}",
                result.error.as_deref().unwrap_or("unknown error")
            );
        }
        result
    }

    async fn deliver_cross_platform(
        &self,
        platform: &str,
        destination: &DeliveryDestination,
        content: &str,
    ) -> SendResult {
        let profile_root = self.profile_root_for(destination.profile.as_deref());
        let mut thread = destination.thread_id().map(str::to_owned);
        let chat_id = match destination.chat_id() {
            Some(chat_id) => chat_id.to_owned(),
            None => match self.home_channel(profile_root.as_deref(), platform) {
                Some(home) => {
                    if thread.is_none() {
                        thread = home.thread_id;
                    }
                    home.chat_id
                }
                None => {
                    return SendResult::failed(
                        format!("No chat_id or home channel for {platform}"),
                        SendErrorKind::NotFound,
                    );
                }
            },
        };
        let messenger = self
            .messenger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(messenger) = messenger else {
            return SendResult::failed(
                "No gateway runner for cross-platform delivery",
                SendErrorKind::NotFound,
            );
        };
        let target = match thread.as_deref() {
            Some(thread) => format!("{platform}:{chat_id}:{thread}"),
            None => format!("{platform}:{chat_id}"),
        };
        match messenger.send_agent_message(&target, content, false).await {
            Ok(delivery) => {
                if destination.mirror {
                    let mirrored = mirror::mirror_delivery(
                        profile_root.as_deref(),
                        platform,
                        &chat_id,
                        &destination.route,
                        content,
                        thread.as_deref(),
                    );
                    if mirrored {
                        eprintln!(
                            "[webhook] Route '{}' delivery mirrored into {platform}:{chat_id} session",
                            destination.route
                        );
                    } else {
                        eprintln!(
                            "[webhook] Route '{}' delivery not mirrored into {platform}:{chat_id} session",
                            destination.route
                        );
                    }
                }
                SendResult::ok(delivery.message_id)
            }
            Err(error) => SendResult::failed(error, SendErrorKind::Unknown),
        }
    }

    async fn deliver_message(
        &self,
        destination: &DeliveryDestination,
        content: &str,
    ) -> SendResult {
        match destination.deliver.as_str() {
            "log" => {
                eprintln!("[webhook] Response ({} chars)", content.len());
                SendResult::ok(None)
            }
            "github_comment" => self.deliver_github_comment(destination, content).await,
            other => {
                self.deliver_cross_platform(other, destination, content)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fire_cron_trigger(
        &self,
        profile: Option<String>,
        route_name: &str,
        job_ref: &str,
        prompt: &str,
        event_type: &str,
        delivery_id: &str,
    ) {
        let profile_root = self
            .profile_root_for(profile.as_deref())
            .or_else(hermes_config::credentials::active_root);
        let trigger = self
            .cron_trigger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let profile_root = match (profile_root, trigger.is_some()) {
            (Some(root), _) => root,
            (None, false) => {
                eprintln!(
                    "[webhook] cron-trigger failed job={job_ref} route={route_name}: no profile root configured"
                );
                return;
            }
            (None, true) => PathBuf::new(),
        };
        let event_context = cron::event_context(event_type, route_name, prompt);
        eprintln!(
            "[webhook] cron-trigger event={event_type} route={route_name} job={job_ref} delivery={delivery_id}"
        );
        let request = CronTriggerRequest {
            profile_root,
            job_ref: job_ref.to_owned(),
            event_type: event_type.to_owned(),
            route_name: route_name.to_owned(),
            prompt: prompt.to_owned(),
            delivery_id: delivery_id.to_owned(),
            event_context,
        };
        let trigger = trigger.unwrap_or_else(cron::default_cron_trigger);
        let job = job_ref.to_owned();
        let route = route_name.to_owned();
        tokio::spawn(async move {
            match trigger(request).await {
                Ok(CronTriggerOutcome::Queued) | Ok(CronTriggerOutcome::Executed) => {}
                Ok(CronTriggerOutcome::NotFound) => {
                    eprintln!(
                        "[webhook] cron-trigger job={job} route={route} did not complete cleanly: job not found"
                    );
                }
                Ok(CronTriggerOutcome::Failed { error }) => {
                    eprintln!(
                        "[webhook] cron-trigger job={job} route={route} did not complete cleanly: {error}"
                    );
                }
                Err(error) => {
                    eprintln!("[webhook] cron-trigger failed job={job} route={route}: {error}");
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_event(
        &self,
        profile: Option<String>,
        route_name: &str,
        route_config: &Value,
        payload: &Value,
        prompt: &str,
        event_type: &str,
        delivery_id: &str,
    ) -> Result<()> {
        let identity = session_chat_id(
            profile.as_deref().unwrap_or("default"),
            route_name,
            delivery_id,
        );
        let extra = render_delivery_extra(route_config.get("deliver_extra"), payload);
        let destination =
            DeliveryDestination::from_route(route_config, extra, route_name, profile.clone());
        let receipt_identity = format!(
            "{}|{}|{}",
            profile.as_deref().unwrap_or("default"),
            route_name,
            delivery_id
        );
        let generation = self.receipt_generation(profile.as_deref(), route_name, delivery_id);
        let now = Instant::now();
        {
            let mut info = self
                .delivery_info
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            info.insert(
                identity.clone(),
                DeliveryInfo {
                    destination,
                    created_at: now,
                    profile: profile.clone(),
                    receipt_identity: receipt_identity.clone(),
                    generation,
                },
            );
        }
        self.prune_delivery_info(now);
        let profile_for_receipt = profile.clone();
        let mut source = SessionSource::new(PlatformId::new("webhook"), identity.clone());
        source.chat_name = Some(format!("webhook/{route_name}"));
        source.chat_type = ChatType::Dm;
        source.user_id = Some(format!("webhook:{route_name}"));
        source.user_name = Some(route_name.to_owned());
        source.profile = profile;
        source.message_id = Some(delivery_id.to_owned());
        let mut event = MessageEvent::text(source, prompt);
        event.message_id = Some(delivery_id.to_owned());
        event.timestamp = Some(0.0);
        let _ = event_type;
        let sender = self
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sender) = sender else {
            bail!("webhook ingress is not listening");
        };
        sender
            .send(event)
            .await
            .map_err(|_| anyhow::anyhow!("webhook inbound channel closed"))?;
        self.record_receipt(
            profile_for_receipt.as_deref(),
            route_name,
            delivery_id,
            "admitted",
        );
        // Keep the receipt generation captured before admission in sync with the durable row.
        let generation =
            self.receipt_generation(profile_for_receipt.as_deref(), route_name, delivery_id);
        if let Some(info) = self
            .delivery_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&identity)
        {
            info.generation = generation;
        }
        Ok(())
    }

    async fn dispatch_settled(&self, event: SettledEvent) {
        let delivery_id = event.delivery_id.clone();
        let identity = format!(
            "{}|{}|{}",
            event.profile.as_deref().unwrap_or("default"),
            event.route_name,
            delivery_id
        );
        if self
            .admit_event(
                event.profile.clone(),
                &event.route_name,
                &event.route_config,
                &event.payload,
                &event.prompt,
                &event.event_type,
                &delivery_id,
            )
            .await
            .is_err()
        {
            eprintln!(
                "[webhook] Coalesced delivery {delivery_id} on route {} was not admitted",
                event.route_name
            );
            self.record_receipt(
                event.profile.as_deref(),
                &event.route_name,
                &delivery_id,
                "admission_failed",
            );
            self.release_delivery_id_for(&identity, event.profile.as_deref());
            for superseded in &event.superseded {
                self.record_receipt(
                    event.profile.as_deref(),
                    &event.route_name,
                    superseded,
                    "admission_failed",
                );
                self.release_delivery_id_for(
                    &format!(
                        "{}|{}|{}",
                        event.profile.as_deref().unwrap_or("default"),
                        event.route_name,
                        superseded
                    ),
                    event.profile.as_deref(),
                );
            }
        } else {
            self.update_receipt(
                event.profile.as_deref(),
                &event.route_name,
                &delivery_id,
                "settled",
            );
        }
    }
}

fn session_chat_id(profile: &str, route: &str, delivery_id: &str) -> String {
    let payload = serde_json::to_vec(&json!([profile, route, delivery_id])).unwrap_or_default();
    format!("webhook:v2:{}", base64_url_safe_no_pad(&payload))
}

fn route_matches_profile(route: &Value, request_profile: Option<&str>) -> bool {
    let configured = match route.get("profile") {
        None => "default",
        Some(Value::String(text)) => text.trim(),
        Some(_) => return false,
    };
    !configured.is_empty() && configured == request_profile.unwrap_or("default")
}

fn write_private_value(root: &Path, filename: &str, value: &Value) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let path = root.join(filename);
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, text.as_bytes())?;
    std::io::Write::write_all(&mut temporary, b"\n")?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn read_private_object(path: &Path) -> serde_json::Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return serde_json::Map::new();
    };
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// Persist the MCP replay cursor beside the route without clobbering the route's stored grant
/// (`subscription_id`, `refresh_before`, `granted_at`, `url`), writing atomically at 0600.
fn store_mcp_cursor(root: &Path, route_name: &str, cursor: &str) {
    let path = root.join(MCP_STATE_FILENAME);
    let mut state = read_private_object(&path);
    let mut entry = state
        .get(route_name)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
    state.insert(route_name.to_owned(), Value::Object(entry));
    if let Err(error) = write_private_value(root, MCP_STATE_FILENAME, &Value::Object(state)) {
        eprintln!("[webhook] MCP event cursor write failed: {error}");
    }
}

fn remove_mcp_route(root: &Path, route_name: &str) {
    if subscriptions::subscriptions_path(root).exists() {
        let _ = subscriptions::mutate_subscriptions(root, |subscriptions| {
            subscriptions.remove(route_name);
            Ok(())
        });
    }
    let state_path = root.join(MCP_STATE_FILENAME);
    if state_path.exists() {
        let mut state = read_private_object(&state_path);
        state.remove(route_name);
        if let Err(error) = write_private_value(root, MCP_STATE_FILENAME, &Value::Object(state)) {
            eprintln!("[webhook] MCP event state removal failed: {error}");
        }
    }
}

async fn health_handler() -> Response {
    json_response(
        StatusCode::OK,
        json!({"status": "ok", "platform": "webhook"}),
    )
}

async fn webhook_handler(
    State(state): State<WebhookAppState>,
    AxumPath(route_name): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_webhook(state.inner, None, route_name, headers, body).await
}

async fn profile_webhook_handler(
    State(state): State<WebhookAppState>,
    AxumPath((profile, route_name)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_webhook(state.inner, Some(profile), route_name, headers, body).await
}

async fn handle_webhook(
    inner: Arc<Inner>,
    request_profile: Option<String>,
    route_name: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_profile = request_profile
        .map(|profile| profile.trim().to_owned())
        .filter(|profile| !profile.is_empty());
    let Some(route_config) = inner.route(&route_name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    };
    if !route_matches_profile(&route_config, request_profile.as_deref()) {
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    }
    if route_config.get("enabled") == Some(&Value::Bool(false)) {
        return error_response(
            StatusCode::FORBIDDEN,
            &format!("Route disabled: {route_name}"),
        );
    }
    if body.len() > inner.config.max_body_bytes
        || headers
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            .is_some_and(|length| length > inner.config.max_body_bytes)
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large");
    }
    let secret = route_secret(&route_config, &inner.config.secret).unwrap_or_default();
    if secret.trim().is_empty() {
        return error_response(
            StatusCode::FORBIDDEN,
            "Webhook route is missing an HMAC secret",
        );
    }
    if signature_pin_error(&route_config).is_some() {
        return error_response(
            StatusCode::FORBIDDEN,
            "Webhook route has an invalid signature pin",
        );
    }
    if secret != INSECURE_NO_AUTH
        && !validate_signature(
            &headers,
            &body,
            secret,
            route_string(&route_config, "signature"),
            &route_name,
        )
    {
        eprintln!("[webhook] Invalid signature for route {route_name}");
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    }
    let mut profile = request_profile.clone();
    if profile.is_none()
        && let Some(base_root) = inner.profile_root()
        && let Some(routed) =
            crate::profile_routing::webhook_profile_for_route(base_root, &route_name)
    {
        profile = Some(routed);
    }
    // A delivery routed to a parked profile is answered retryably before any rate-limit or
    // delivery-id record, so the provider's retry is processed once the profile is served again.
    if let Some(routed) = profile.as_deref().filter(|name| *name != "default")
        && let Some(root) = inner.profile_root_for(Some(routed))
        && crate::profile_routing::profile_is_parked(&root)
    {
        let message = if request_profile.is_some() {
            format!("Profile {routed} is not being served; retry this delivery")
        } else {
            "The routed profile is not being served right now; retry this delivery".to_owned()
        };
        let mut response = error_response(StatusCode::SERVICE_UNAVAILABLE, &message);
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("30"),
        );
        return response;
    }
    let now_instant = Instant::now();
    if !inner.record_rate_limit_hit(&route_name, now_instant, profile.as_deref()) {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "Rate limit exceeded");
    }
    let Some(mut payload) = parse_body(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "Cannot parse body");
    };
    if mcp_event_block(&route_config).is_some() && payload.is_object() {
        if let Some(kind_value) = payload.get("type") {
            match kind_value.as_str() {
                Some("verification") => {
                    let challenge = payload
                        .get("challenge")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if challenge.is_empty() || challenge.chars().count() > MAX_CHALLENGE_CHARS {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "Invalid verification challenge",
                        );
                    }
                    return json_response(StatusCode::OK, json!({"challenge": challenge}));
                }
                Some("terminated") => {
                    if let Some(root) = inner.profile_root_for(profile.as_deref()) {
                        remove_mcp_route(&root, &route_name);
                        inner
                            .dynamic
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .routes
                            .remove(&route_name);
                    }
                    let deliver = route_string(&route_config, "deliver").unwrap_or("log");
                    if deliver != "log" {
                        let event = mcp_event_block(&route_config)
                            .cloned()
                            .unwrap_or(Value::Null);
                        let error = payload.get("error").and_then(Value::as_object);
                        let message = error
                            .and_then(|error| error.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("no reason given");
                        let detail: String = hermes_tools::mcp::sanitize_error(message)
                            .chars()
                            .take(200)
                            .collect();
                        let code = match error.and_then(|error| error.get("code")) {
                            Some(Value::String(text)) => text.clone(),
                            Some(other) => other.to_string(),
                            None => "None".to_owned(),
                        };
                        let server = event.get("server").and_then(Value::as_str).unwrap_or("");
                        let name = event.get("name").and_then(Value::as_str).unwrap_or("");
                        let notice = format!(
                            "MCP server '{server}' ended the subscription to '{name}': {detail} (code {code}). Subscribe again to keep receiving these events."
                        );
                        let extra =
                            render_delivery_extra(route_config.get("deliver_extra"), &payload);
                        let destination = DeliveryDestination::from_route(
                            &route_config,
                            extra,
                            &route_name,
                            profile.clone(),
                        );
                        let result = inner.deliver_message(&destination, &notice).await;
                        if !result.success {
                            eprintln!(
                                "[webhook] MCP event terminated notice delivery failed for {route_name}: {}",
                                result.error.as_deref().unwrap_or("unknown error")
                            );
                        }
                        inner.record_receipt(
                            profile.as_deref(),
                            &route_name,
                            &format!("mcp-terminated:{route_name}"),
                            if result.success {
                                "delivered"
                            } else {
                                "delivery_failed"
                            },
                        );
                    }
                    return json_response(StatusCode::OK, json!({"status": "terminated"}));
                }
                Some("gap") => {
                    if let (Some(root), Some(cursor)) = (
                        inner.profile_root_for(profile.as_deref()),
                        payload
                            .get("cursor")
                            .and_then(Value::as_str)
                            .filter(|c| !c.is_empty()),
                    ) {
                        store_mcp_cursor(&root, &route_name, cursor);
                    }
                    return json_response(StatusCode::OK, json!({"status": "gap"}));
                }
                // The sketch: a body with a top-level `type` is a control envelope. Acknowledge
                // one this client does not know (a later revision's) without starting a run; a
                // non-string `type` is still a control envelope and reports `type: null`.
                other => {
                    return json_response(
                        StatusCode::OK,
                        json!({"status": "ignored", "type": other}),
                    );
                }
            }
        }
        if let (Some(root), Some(cursor)) = (
            inner.profile_root_for(profile.as_deref()),
            payload
                .get("cursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty()),
        ) {
            store_mcp_cursor(&root, &route_name, cursor);
        }
    }
    let mut delivery_id = mcp_event_delivery_id(&route_config, &payload)
        .unwrap_or_else(|| delivery_id_from_headers(&headers));
    let _ = &mut delivery_id;
    let event_type = {
        let from_header = [
            header_str(&headers, "X-GitHub-Event"),
            header_str(&headers, "X-GitLab-Event"),
        ]
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .map(str::to_owned);
        from_header
            .or_else(|| {
                payload
                    .get("event_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| {
                payload
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_owned())
    };
    if let Some(allowed) = route_config.get("events").and_then(Value::as_array)
        && !allowed.is_empty()
        && !allowed
            .iter()
            .any(|event| event.as_str() == Some(event_type.as_str()))
    {
        return json_response(
            StatusCode::OK,
            json!({"status": "ignored", "event": event_type}),
        );
    }
    let route_profile_root = inner.profile_root_for(profile.as_deref());
    if !route_filters_match(
        &route_config,
        &payload,
        &event_type,
        &headers,
        route_profile_root.as_deref(),
    ) {
        return json_response(
            StatusCode::OK,
            json!({"status": "ignored", "reason": "filter", "route": route_name}),
        );
    }
    if let Some(script) = route_config
        .get("script")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|script| !script.is_empty())
    {
        match scripts::run_route_script(
            route_profile_root.as_deref(),
            script,
            &payload,
            inner.config.script_timeout_seconds,
        )
        .await
        {
            ScriptOutcome::Continue(transformed) => payload = transformed,
            ScriptOutcome::Ignore { .. } => {
                eprintln!("[webhook] script ignored event={event_type} route={route_name}");
                return json_response(
                    StatusCode::OK,
                    json!({"status": "ignored", "reason": "script", "route": route_name}),
                );
            }
        }
    }
    let prompt = render_mcp_event_prompt(&route_config, &payload, &event_type, &route_name)
        .unwrap_or_else(|| {
            render_prompt(
                route_string(&route_config, "prompt").unwrap_or(""),
                &payload,
                &event_type,
                &route_name,
            )
        });
    let cron_job = route_cron_job(&route_config);
    let prompt = if cron_job.is_some() {
        prompt
    } else {
        apply_route_skills(route_profile_root.as_deref(), &prompt, &route_config)
    };
    let now = now_epoch();
    let identity = format!(
        "{}|{}|{}",
        profile.as_deref().unwrap_or("default"),
        route_name,
        delivery_id
    );
    let non_durable = route_bool(&route_config, "deliver_only", false)
        || cron_job.is_some()
        || route_config.get("coalesce").is_some_and(Value::is_object);
    let admitted = if non_durable {
        inner.record_delivery_id(&identity, profile.as_deref(), Instant::now())
    } else {
        inner.claim_admission(
            &identity,
            profile.as_deref(),
            &route_name,
            &delivery_id,
            Instant::now(),
        )
    };
    if !admitted {
        return json_response(
            StatusCode::OK,
            json!({"status": "duplicate", "delivery_id": delivery_id}),
        );
    }
    if let Some(job_ref) = cron_job.as_deref() {
        inner.record_receipt(profile.as_deref(), &route_name, &delivery_id, "cron_queued");
        inner.fire_cron_trigger(
            profile.clone(),
            &route_name,
            job_ref,
            &prompt,
            &event_type,
            &delivery_id,
        );
        return json_response(
            StatusCode::ACCEPTED,
            json!({
                "status": "accepted",
                "route": route_name,
                "cron_job": job_ref,
                "event": event_type,
                "delivery_id": delivery_id
            }),
        );
    }
    let deliver = route_string(&route_config, "deliver").unwrap_or("log");
    if route_bool(&route_config, "deliver_only", false) {
        let extra = render_delivery_extra(route_config.get("deliver_extra"), &payload);
        let destination =
            DeliveryDestination::from_route(&route_config, extra, &route_name, profile.clone());
        eprintln!(
            "[webhook] direct-deliver event={event_type} route={route_name} target={deliver} msg_len={} delivery={delivery_id}",
            prompt.len()
        );
        let result = inner.deliver_message(&destination, &prompt).await;
        if result.success {
            inner.record_receipt(profile.as_deref(), &route_name, &delivery_id, "delivered");
            return json_response(
                StatusCode::OK,
                json!({"status": "delivered", "route": route_name, "target": deliver, "delivery_id": delivery_id}),
            );
        }
        inner.record_receipt(
            profile.as_deref(),
            &route_name,
            &delivery_id,
            "delivery_failed",
        );
        return json_response(
            StatusCode::BAD_GATEWAY,
            json!({"status": "error", "error": "Delivery failed", "delivery_id": delivery_id}),
        );
    }
    if let Some(coalesce) = route_config
        .get("coalesce")
        .filter(|value| value.is_object())
    {
        let Some(engine) = inner.coalescer.get() else {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "Coalescer unavailable");
        };
        if engine.enqueue(
            &route_name,
            coalesce,
            payload.clone(),
            &event_type,
            prompt.clone(),
            delivery_id.clone(),
            profile.clone(),
            route_config.clone(),
            now,
        ) {
            inner.record_receipt(profile.as_deref(), &route_name, &delivery_id, "coalesced");
            return json_response(
                StatusCode::ACCEPTED,
                json!({"status": "coalesced", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
            );
        }
    }
    match inner
        .admit_event(
            profile.clone(),
            &route_name,
            &route_config,
            &payload,
            &prompt,
            &event_type,
            &delivery_id,
        )
        .await
    {
        Ok(()) => json_response(
            StatusCode::ACCEPTED,
            json!({"status": "accepted", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
        ),
        Err(error) => {
            inner.record_receipt(
                profile.as_deref(),
                &route_name,
                &delivery_id,
                "admission_failed",
            );
            inner.release_delivery_id_for(&identity, profile.as_deref());
            eprintln!("[webhook] admission failed for {route_name}: {error:#}");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Admission unavailable; retry this delivery",
            )
        }
    }
}

impl WebhookPlatform {
    pub fn new(config: WebhookConfig) -> Result<Self> {
        if config.max_body_bytes == 0 {
            bail!("max_body_bytes must be positive");
        }
        let inner = Arc::new(Inner {
            config,
            dynamic: Mutex::default(),
            seen: Mutex::default(),
            rate: Mutex::default(),
            delivery_info: Mutex::default(),
            messenger: Mutex::default(),
            gh_runner: Mutex::default(),
            cron_trigger: Mutex::default(),
            inbound: Mutex::default(),
            coalescer: OnceLock::new(),
            connected: Mutex::new(false),
            fatal_error: Mutex::default(),
        });
        let weak = Arc::downgrade(&inner);
        let dispatch: coalesce::DispatchFn = Arc::new(move |event| {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(inner) = weak.upgrade() {
                    inner.dispatch_settled(event).await;
                }
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        });
        let coalescer = match inner.profile_root().map(Path::to_path_buf) {
            Some(root) => Coalescer::with_store(dispatch, Arc::new(LedgerCoalesceStore { root })),
            None => Coalescer::new(dispatch),
        };
        if let Some(root) = inner.profile_root().map(Path::to_path_buf) {
            let ledger = hermes_sqlite::SqliteWebhookLedger::open(&root);
            match ledger.recover_stale_receipts(
                now_epoch(),
                RECEIPT_RECOVERY_STALE_SECONDS,
                IDEMPOTENCY_TTL_SECONDS,
            ) {
                Ok(recovered) if !recovered.is_empty() => {
                    eprintln!(
                        "[webhook] recovered {} stale admission receipt(s) on startup",
                        recovered.len()
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("[webhook] stale receipt recovery failed: {error}");
                }
            }
        }
        let _ = inner.coalescer.set(coalescer);
        Ok(Self {
            inner,
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    pub fn config(&self) -> &WebhookConfig {
        &self.inner.config
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn attach_messenger(&self, messenger: Arc<GatewayMessenger>) {
        *self
            .inner
            .messenger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(messenger);
    }

    /// Override the `github_comment` CLI runner (tests and embedders).
    pub fn set_gh_runner(&self, runner: GhRunner) {
        *self
            .inner
            .gh_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runner);
    }

    /// Override the `cron_job` route trigger (tests and embedders).
    pub fn set_cron_trigger(&self, trigger: CronTriggerFn) {
        *self
            .inner
            .cron_trigger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(trigger);
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn validate_all(&self) -> Result<()> {
        for (name, route) in &self.inner.config.routes {
            validate_route(
                name,
                route,
                &self.inner.config.secret,
                &self.inner.config.host,
            )
            .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
}

#[async_trait]
impl Platform for WebhookPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("webhook")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_media: false,
            max_message_length: None,
            length_unit: LengthUnit::Chars,
            ..PlatformCapabilities::default()
        }
    }

    async fn connect(&self) -> Result<bool> {
        if let Err(error) = self.validate_all() {
            eprintln!("{error}");
            *self
                .inner
                .fatal_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(("webhook_invalid_route".to_owned(), error.to_string(), false));
            return Ok(false);
        }
        let host = if self.inner.config.host.trim().is_empty() {
            DEFAULT_HOST
        } else {
            self.inner.config.host.trim()
        };
        let listener = tokio::net::TcpListener::bind((host, self.inner.config.port))
            .await
            .with_context(|| {
                format!(
                    "bind the webhook server on {host}:{}",
                    self.inner.config.port
                )
            })?;
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        *self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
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
        if let Some(engine) = self.inner.coalescer.get() {
            engine.flush().await;
        }
        let _ = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(())
    }

    async fn listen(
        &self,
        inbound: InboundSender,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let listener = {
            let mut slot = self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.take()
        };
        let listener = match listener {
            Some(listener) => listener,
            None => {
                let host = if self.inner.config.host.trim().is_empty() {
                    DEFAULT_HOST
                } else {
                    self.inner.config.host.trim()
                };
                tokio::net::TcpListener::bind((host, self.inner.config.port))
                    .await
                    .context("bind the webhook server")?
            }
        };
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbound);
        if let Some(engine) = self.inner.coalescer.get() {
            engine.restore(now_epoch()).await;
        }
        let stop = tokio_util::sync::CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/webhooks/{route_name}", post(webhook_handler))
            .route(
                "/p/{profile}/webhooks/{route_name}",
                post(profile_webhook_handler),
            )
            .with_state(WebhookAppState {
                inner: Arc::clone(&self.inner),
            })
            .layer(DefaultBodyLimit::max(self.inner.config.max_body_bytes + 1));
        let combined = tokio_util::sync::CancellationToken::new();
        {
            let combined = combined.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = shutdown.cancelled() => combined.cancel(),
                    () = stop.cancelled() => combined.cancel(),
                }
            });
        }
        axum::serve(listener, app)
            .with_graceful_shutdown(combined.cancelled_owned())
            .await
            .context("webhook HTTP server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if delivery::is_autonomous_silence_response(content) {
            eprintln!("[webhook] Response for {chat_id} is a silence marker — not delivering");
            return SendResult::ok(None);
        }
        let info = self
            .inner
            .delivery_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned();
        let Some(info) = info else {
            eprintln!("[webhook] Destination unavailable for {chat_id}");
            return SendResult::failed(
                "Webhook destination unavailable or unauthorized",
                SendErrorKind::Forbidden,
            );
        };
        let result = self.inner.deliver_message(&info.destination, content).await;
        self.inner.finalize_delivery_receipt(
            &info,
            if result.success {
                "settled"
            } else {
                "delivery_failed"
            },
        );
        result
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": chat_id, "type": "dm"})
    }
}

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("WEBHOOK_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("WEBHOOK_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

/// Registry entry (`platforms.webhook`). Runs when explicitly enabled or `WEBHOOK_ENABLED=true`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "webhook",
        "Webhook",
        PlatformSource::Builtin,
        &[],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let mut parsed = WebhookConfig::from_extra(&config.extra, &env);
            if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                parsed.profile_root = Some(PathBuf::from(root));
            }
            match WebhookPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[webhook] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
