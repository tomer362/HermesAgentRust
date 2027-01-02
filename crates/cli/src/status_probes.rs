//! Bounded active probes for `hermes status --deep` and local credential checks for `--full`.
//!
//! Mirrors the network checks upstream runs from `hermes_cli/status.py` (`_render_deep`) and
//! `hermes_cli/status_auth.py` (`_render_nous_gateway`), plus connection checks for the
//! platforms this port can talk to (Telegram `getMe`, Discord `users/@me`, Slack `auth.test`,
//! Matrix `whoami`) and a Nous Portal entitlement lookup for the managed Tool Gateway.
//!
//! Every request goes through the injectable [`ProbeRunner`] seam with a hard timeout bound;
//! tests drive it with a scripted fake runner and loopback HTTP servers. Details are always
//! sanitized through the shared redaction pass and explicit token replacement, and truncated
//! before printing. See `docs/parity/STATUS_DEEP_PROBES_PARITY.md`. Endpoint overrides for
//! tests/staging:
//!
//! - [`OPENROUTER_URL_ENV`] (default `https://openrouter.ai/api/v1/models`)
//! - `HERMES_PORTAL_BASE_URL` / `NOUS_PORTAL_BASE_URL` or auth-store `portal_base_url`
//! - standard platform base-URL variables (`TELEGRAM_BASE_URL`, `DISCORD_API_BASE`,
//!   `SLACK_API_BASE_URL`, `MATRIX_HOMESERVER`)
//! - `HERMES_STATUS_PROBE_TIMEOUT` (seconds, clamped to 0.5..=15; default 5)

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_providers::oauth::nous;
use hermes_providers::pool::{AUTH_TYPE_OAUTH, Pool, Strategy};
use serde_json::{Value, json};

/// Endpoint override for the OpenRouter model-list connectivity probe.
pub(crate) const OPENROUTER_URL_ENV: &str = "HERMES_STATUS_OPENROUTER_URL";
const DEFAULT_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/models";
const DEFAULT_NOUS_PORTAL_URL: &str = "https://portal.nousresearch.com";
const DEFAULT_TELEGRAM_BASE: &str = "https://api.telegram.org/bot";
const DEFAULT_DISCORD_BASE: &str = "https://discord.com/api/v10";
const DEFAULT_SLACK_BASE: &str = "https://slack.com/api";

const PROBE_TIMEOUT_ENV: &str = "HERMES_STATUS_PROBE_TIMEOUT";
const DEFAULT_TIMEOUT_SECONDS: f64 = 5.0;
const MIN_TIMEOUT_SECONDS: f64 = 0.5;
const MAX_TIMEOUT_SECONDS: f64 = 15.0;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_DETAIL_CHARS: usize = 160;
const REDACTED: &str = "[REDACTED]";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProbeStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl ProbeStatus {
    fn glyph(self) -> &'static str {
        match self {
            Self::Ok => "\u{2713}",
            Self::Warn => "\u{26a0}",
            Self::Fail => "\u{2717}",
            Self::Skip => "\u{2013}",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProbeRow {
    pub label: String,
    pub status: ProbeStatus,
    pub detail: String,
}

impl ProbeRow {
    fn new(label: impl Into<String>, status: ProbeStatus, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status,
            detail: detail.into(),
        }
    }

    /// `✓ detail` / `✗ detail` / `⚠ detail` / `– detail` for `status` output rows.
    pub(crate) fn rendered(&self) -> String {
        let glyph = self.status.glyph();
        if self.detail.is_empty() {
            glyph.to_owned()
        } else {
            format!("{glyph} {}", self.detail)
        }
    }
}

/// One HTTP request issued by a status probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProbeRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

impl ProbeRequest {
    fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET",
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    fn post_json(url: impl Into<String>, body: &Value) -> Self {
        Self {
            method: "POST",
            url: url.into(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: Some(body.to_string()),
        }
    }

    fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProbeResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProbeError {
    Timeout,
    Transport(String),
    Request(String),
}

/// Injectable transport for every active status probe.
#[async_trait]
pub(crate) trait ProbeRunner: Send + Sync {
    async fn execute(
        &self,
        request: ProbeRequest,
        timeout: Duration,
    ) -> Result<ProbeResponse, ProbeError>;
}

/// Production HTTP runner: one bounded reqwest request with a capped response body.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HttpRunner;

#[async_trait]
impl ProbeRunner for HttpRunner {
    async fn execute(
        &self,
        request: ProbeRequest,
        timeout: Duration,
    ) -> Result<ProbeResponse, ProbeError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .map_err(|error| ProbeError::Request(error.to_string()))?;
        let method = match request.method {
            "POST" => reqwest::Method::POST,
            _ => reqwest::Method::GET,
        };
        let mut builder = client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let mut response = builder.send().await.map_err(classify_reqwest_error)?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while body.len() < MAX_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let room = MAX_BODY_BYTES - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                Ok(None) => break,
                Err(error) => return Err(classify_reqwest_error(error)),
            }
        }
        Ok(ProbeResponse {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

fn classify_reqwest_error(error: reqwest::Error) -> ProbeError {
    if error.is_timeout() {
        ProbeError::Timeout
    } else if error.is_builder() {
        ProbeError::Request(error.to_string())
    } else {
        ProbeError::Transport(error.to_string())
    }
}

/// Runtime probe timeout from `HERMES_STATUS_PROBE_TIMEOUT` (bounded seconds).
pub(crate) fn probe_timeout() -> Duration {
    let raw = std::env::var(PROBE_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok());
    clamp_timeout(raw)
}

fn clamp_timeout(seconds: Option<f64>) -> Duration {
    let seconds = seconds
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
        .clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS);
    Duration::from_secs_f64(seconds)
}

async fn execute_bounded(
    runner: &dyn ProbeRunner,
    request: ProbeRequest,
    timeout: Duration,
) -> Result<ProbeResponse, ProbeError> {
    match tokio::time::timeout(timeout, runner.execute(request, timeout)).await {
        Ok(result) => result,
        Err(_) => Err(ProbeError::Timeout),
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_value(env: &ProfileEnv, name: &str) -> Option<String> {
    nonempty(env.resolve(name, |name| std::env::var(name).ok()))
}

fn config_string(config: &Value, path: &str) -> Option<String> {
    nonempty(
        doc::get_path(config, path)
            .ok()
            .flatten()
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

fn expand_placeholder(value: &str, env: &ProfileEnv) -> String {
    let trimmed = value.trim();
    if let Some(name) = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    {
        let name = name.strip_prefix("env:").unwrap_or(name).trim();
        if !name.is_empty()
            && let Some(resolved) = env_value(env, name)
        {
            return resolved;
        }
    }
    trimmed.to_owned()
}

fn read_auth_store(root: &Path) -> Option<Value> {
    let path = root.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

/// First usable token field of a credential-pool entry for `provider` in `root/auth.json`.
fn pool_secret(root: &Path, provider: &str) -> Option<String> {
    let store = read_auth_store(root)?;
    let entries = store.get("credential_pool")?.get(provider)?.as_array()?;
    for entry in entries {
        if entry.get("last_status").and_then(Value::as_str) == Some("dead") {
            continue;
        }
        for key in ["access_token", "api_key", "runtime_api_key", "token", "key"] {
            if let Some(value) = nonempty(entry.get(key).and_then(Value::as_str).map(str::to_owned))
            {
                return Some(value);
            }
        }
    }
    None
}

fn platform_config_value<'a>(
    config: &'a Value,
    platform: &str,
    fields: &[&str],
) -> Option<&'a Value> {
    let section = doc::get_path(config, &format!("platforms.{platform}"))
        .ok()
        .flatten()?;
    if !section.is_object() {
        return None;
    }
    fields.iter().find_map(|field| section.get(*field))
}

fn platform_config_string(config: &Value, platform: &str, fields: &[&str]) -> Option<String> {
    nonempty(
        platform_config_value(config, platform, fields)
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

fn platform_secret(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    platform: &str,
    variable: &str,
    provider: &str,
    config_fields: &[&str],
) -> Option<String> {
    env_value(env, variable)
        .or_else(|| {
            platform_config_string(config, platform, config_fields)
                .map(|value| expand_placeholder(&value, env))
                .filter(|value| !value.contains("${"))
        })
        .or_else(|| pool_secret(root, provider))
}

fn platform_base(
    config: &Value,
    env: &ProfileEnv,
    platform: &str,
    config_fields: &[&str],
    variable: &str,
    default: &str,
) -> String {
    let configured = env_value(env, variable).or_else(|| {
        platform_config_string(config, platform, config_fields)
            .map(|value| expand_placeholder(&value, env))
    });
    let base = configured.unwrap_or_else(|| default.to_owned());
    if base.starts_with("http://") || base.starts_with("https://") {
        base.trim_end_matches('/').to_owned()
    } else {
        default.trim_end_matches('/').to_owned()
    }
}

static SECRET_ASSIGNMENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)\b((?:password|passwd|passphrase|pass|token|api[_-]?key|apikey|client[_-]?secret|access[_-]?token|refresh[_-]?token|secret|credential)s?\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s&,;]+)"#,
    )
    .expect("status probe secret assignment pattern")
});

/// Remove known secret values, run the shared redaction pass, scrub key=value / key: value
/// credential assignments and URL secrets, collapse whitespace and bound the result before it
/// reaches `status` output.
fn sanitize_detail(text: &str, secrets: &[String]) -> String {
    let mut cleaned = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret.as_str(), REDACTED);
        }
    }
    let cleaned = hermes_tools::redact::redact_sensitive_text(&cleaned, true);
    let cleaned = SECRET_ASSIGNMENT.replace_all(&cleaned, "${1}[REDACTED]");
    let cleaned = hermes_tools::redact::redact_log_urls(&cleaned);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_DETAIL_CHARS {
        return collapsed;
    }
    let mut bounded: String = collapsed.chars().take(MAX_DETAIL_CHARS).collect();
    bounded.push_str("...");
    bounded
}

fn error_detail(error: &ProbeError, secrets: &[String]) -> String {
    match error {
        ProbeError::Timeout => "timed out".to_owned(),
        ProbeError::Transport(message) | ProbeError::Request(message) => {
            sanitize_detail(&format!("error: {message}"), secrets)
        }
    }
}

fn json_body(response: &ProbeResponse) -> Option<Value> {
    serde_json::from_str(&response.body).ok()
}

fn auth_rejected(status: u16) -> bool {
    matches!(status, 401 | 403)
}

/// Local (no-network) Nous Portal / Tool Gateway state derived from the profile auth store,
/// environment and managed-tool selections in config.
#[derive(Clone, Debug)]
pub(crate) struct NousState {
    pub identity: ProbeRow,
    pub managed_tools: String,
    pub entitlement_message: Option<String>,
    token: Option<String>,
    portal_base_url: String,
}

impl NousState {
    pub(crate) fn gateway_skipped(&self, reason: &str) -> ProbeRow {
        ProbeRow::new("Tool Gateway", ProbeStatus::Skip, reason)
    }
}

fn nous_account_token(root: &Path, state: &Value) -> Option<String> {
    let direct = nonempty(
        state
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
    .or_else(|| {
        nonempty(
            state
                .get("tokens")
                .and_then(|tokens| tokens.get("access_token"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    });
    if direct.is_some() {
        return direct;
    }
    if state.get("auth_method").and_then(Value::as_str) == Some("anonymous")
        && let Some(token) = nonempty(
            state
                .get("connectors_token")
                .and_then(|token| token.get("access_token"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    {
        return Some(token);
    }
    Pool::load(root, "nous", Strategy::for_profile(root, "nous"))
        .ok()
        .and_then(|pool| {
            pool.entries()
                .iter()
                .find(|entry| entry.auth_type == AUTH_TYPE_OAUTH)
                .map(|entry| entry.access_token.trim().to_owned())
        })
        .filter(|token| !token.is_empty())
}

fn nous_managed_tool_selections(config: &Value) -> Vec<String> {
    let mut selected = Vec::new();
    for (key, path, field, expected) in [
        ("web", "web", "backend", "nous"),
        ("image_gen", "image_gen", "provider", "nous"),
        ("video_gen", "video_gen", "provider", "nous"),
        ("tts", "tts", "provider", "nous"),
        ("stt", "stt", "provider", "nous"),
        ("browser", "browser", "cloud_provider", "nous"),
    ] {
        let provider = config_string(config, &format!("{path}.{field}"))
            .map(|value| value.to_ascii_lowercase());
        let legacy = path == "web"
            && doc::get_path(config, "web.use_gateway")
                .ok()
                .flatten()
                .and_then(Value::as_bool)
                == Some(true);
        if provider.as_deref() == Some(expected) || legacy {
            selected.push(key.to_owned());
        }
    }
    selected
}

/// Resolve the local Nous state without network I/O.
pub(crate) fn nous_local_state(root: &Path, config: &Value, env: &ProfileEnv) -> NousState {
    let state =
        hermes_providers::oauth::store::load_provider_state(root, "nous").unwrap_or(Value::Null);
    let guest = hermes_providers::oauth::nous::is_guest_state(&state);
    let account_token = nous_account_token(root, &state);
    let logged_in = !guest
        && (account_token.is_some()
            || state.get("logged_in").and_then(Value::as_bool) == Some(true));
    let explicit_token = env_value(env, "TOOL_GATEWAY_USER_TOKEN");
    let token = explicit_token.clone().or_else(|| account_token.clone());
    let identity = if explicit_token.is_some() && !logged_in {
        ProbeRow::new("Nous Portal", ProbeStatus::Ok, "gateway token configured")
    } else if logged_in {
        ProbeRow::new("Nous Portal", ProbeStatus::Ok, "logged in")
    } else if guest && account_token.is_some() {
        ProbeRow::new("Nous Portal", ProbeStatus::Ok, "free tier")
    } else if env_value(env, "NOUS_API_KEY").is_some() {
        ProbeRow::new(
            "Nous Portal",
            ProbeStatus::Warn,
            "inference key configured (run `hermes portal` to log in)",
        )
    } else {
        ProbeRow::new(
            "Nous Portal",
            ProbeStatus::Skip,
            "not logged in (run: hermes portal)",
        )
    };
    let selections = nous_managed_tool_selections(config);
    let managed_tools = if selections.is_empty() {
        "none selected".to_owned()
    } else {
        selections.join(", ")
    };
    let portal_base_url = env_value(env, "HERMES_PORTAL_BASE_URL")
        .or_else(|| env_value(env, "NOUS_PORTAL_BASE_URL"))
        .or_else(|| {
            nonempty(
                state
                    .get("portal_base_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        })
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        .unwrap_or_else(|| DEFAULT_NOUS_PORTAL_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    let account_info = local_nous_account_info(
        root,
        &state,
        guest,
        account_token.as_deref(),
        &portal_base_url,
    );
    let entitlement_message = local_nous_entitlement(account_info.as_ref());
    NousState {
        identity,
        managed_tools,
        entitlement_message,
        token,
        portal_base_url,
    }
}

/// Resolve a local, no-network normalized Portal account snapshot: the process cache when
/// present, else a verified unexpired JWT's local claims snapshot.
fn local_nous_account_info(
    root: &Path,
    state: &Value,
    guest: bool,
    token: Option<&str>,
    portal_base_url: &str,
) -> Option<hermes_providers::nous_account::NousPortalAccountInfo> {
    if let Some(info) = hermes_providers::nous_account::cached_nous_portal_account_info(root, true)
    {
        return Some(info);
    }
    if guest {
        return None;
    }
    let token = token?;
    let state = if state.is_object() {
        state.clone()
    } else {
        json!({})
    };
    hermes_providers::nous_account::info_from_valid_jwt(
        token,
        &state,
        Some(portal_base_url),
        hermes_providers::nous_account::ACCESS_TOKEN_REFRESH_SKEW_SECONDS as i64,
        hermes_providers::nous_account::now_epoch(),
    )
}

fn local_nous_entitlement(
    account: Option<&hermes_providers::nous_account::NousPortalAccountInfo>,
) -> Option<String> {
    let info = account?;
    if info.tool_gateway_entitled() {
        return None;
    }
    if !info.logged_in && !info.inference_credential_present {
        return None;
    }
    hermes_providers::nous_account::format_nous_portal_entitlement_message(
        Some(info),
        &hermes_providers::nous_account::EntitlementMessageOptions {
            capability: "managed web, image, TTS, STT, browser, and Modal tools",
            ..hermes_providers::nous_account::EntitlementMessageOptions::default()
        },
    )
}

/// Probe the Nous Portal account endpoint to verify the stored token and Tool Gateway
/// entitlement (upstream `/api/oauth/account`).
pub(crate) async fn probe_nous_gateway(
    state: &NousState,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let Some(token) = state.token.clone() else {
        return state.gateway_skipped("no Nous token configured");
    };
    let secrets = vec![token.clone()];
    let url = format!("{}/api/oauth/account", state.portal_base_url);
    let request = ProbeRequest::get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", status_user_agent());
    let response = match execute_bounded(runner, request, timeout).await {
        Ok(response) => response,
        Err(error) => {
            return ProbeRow::new(
                "Tool Gateway",
                ProbeStatus::Fail,
                error_detail(&error, &secrets),
            );
        }
    };
    if (200..300).contains(&response.status) {
        let payload = json_body(&response).unwrap_or(Value::Null);
        let paid = payload.get("paid_service_access").and_then(Value::as_bool) == Some(true)
            || payload
                .pointer("/paid_service_access/allowed")
                .and_then(Value::as_bool)
                == Some(true);
        let tool_access = payload.get("tool_access");
        let tool_enabled = tool_access
            .and_then(|access| access.get("enabled"))
            .and_then(Value::as_bool)
            == Some(true);
        if paid || tool_enabled {
            return ProbeRow::new(
                "Tool Gateway",
                ProbeStatus::Ok,
                "available (Nous Portal entitlement verified)",
            );
        }
        let explicitly_disabled = payload.get("managed_tools").and_then(Value::as_bool)
            == Some(false)
            || payload.get("paid_service_access").and_then(Value::as_bool) == Some(false)
            || tool_access
                .and_then(|access| access.get("enabled"))
                .and_then(Value::as_bool)
                == Some(false);
        return ProbeRow::new(
            "Tool Gateway",
            ProbeStatus::Warn,
            if explicitly_disabled {
                "not enabled for this account"
            } else {
                "account reachable; Tool Gateway entitlement not reported"
            },
        );
    }
    if auth_rejected(response.status) {
        ProbeRow::new(
            "Tool Gateway",
            ProbeStatus::Fail,
            format!("authentication rejected (HTTP {})", response.status),
        )
    } else {
        ProbeRow::new(
            "Tool Gateway",
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        )
    }
}

fn status_user_agent() -> String {
    format!("hermes-status/{}", env!("CARGO_PKG_VERSION"))
}

/// OpenRouter connectivity probe; returns the detail string used by the existing `status --deep`
/// `OpenRouter:` row (`no key configured`, `reachable`, `error (HTTP N)`, or a redacted error).
pub(crate) async fn probe_openrouter(
    root: &Path,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> String {
    let Some(key) =
        env_value(env, "OPENROUTER_API_KEY").or_else(|| pool_secret(root, "openrouter"))
    else {
        return "no key configured".to_owned();
    };
    let url =
        env_value(env, OPENROUTER_URL_ENV).unwrap_or_else(|| DEFAULT_OPENROUTER_URL.to_owned());
    let request = ProbeRequest::get(url)
        .header("Authorization", format!("Bearer {key}"))
        .header("Accept", "application/json")
        .header("User-Agent", status_user_agent());
    let secrets = vec![key];
    match execute_bounded(runner, request, timeout).await {
        Ok(response) if (200..300).contains(&response.status) => "reachable".to_owned(),
        Ok(response) => format!("error (HTTP {})", response.status),
        Err(error) => error_detail(&error, &secrets),
    }
}

fn platform_skipped(label: &str, detail: &str) -> ProbeRow {
    ProbeRow::new(label, ProbeStatus::Skip, detail)
}

async fn probe_telegram(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let label = "telegram";
    let Some(token) = platform_secret(
        root,
        config,
        env,
        label,
        "TELEGRAM_BOT_TOKEN",
        "telegram",
        &["token", "bot_token"],
    ) else {
        return ProbeRow::new(
            label,
            ProbeStatus::Warn,
            "missing TELEGRAM_BOT_TOKEN (cannot probe)",
        );
    };
    let base = platform_base(
        config,
        env,
        label,
        &["base_url"],
        "TELEGRAM_BASE_URL",
        DEFAULT_TELEGRAM_BASE,
    );
    let url = format!("{base}{token}/getMe");
    let request = ProbeRequest::get(url).header("User-Agent", status_user_agent());
    let secrets = vec![token];
    let response = match execute_bounded(runner, request, timeout).await {
        Ok(response) => response,
        Err(error) => {
            return ProbeRow::new(label, ProbeStatus::Fail, error_detail(&error, &secrets));
        }
    };
    if (200..300).contains(&response.status) {
        let body = json_body(&response).unwrap_or(Value::Null);
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            let username = body
                .pointer("/result/username")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let detail = match username {
                Some(username) => format!("connected (@{})", sanitize_detail(username, &secrets)),
                None => "connected".to_owned(),
            };
            ProbeRow::new(label, ProbeStatus::Ok, detail)
        } else {
            let description = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("request rejected");
            ProbeRow::new(
                label,
                ProbeStatus::Fail,
                format!("error: {}", sanitize_detail(description, &secrets)),
            )
        }
    } else if auth_rejected(response.status) || response.status == 404 {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("authentication failed (HTTP {})", response.status),
        )
    } else {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        )
    }
}

async fn probe_discord(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let label = "discord";
    let Some(token) = platform_secret(
        root,
        config,
        env,
        label,
        "DISCORD_BOT_TOKEN",
        "discord",
        &["token", "bot_token"],
    ) else {
        return ProbeRow::new(
            label,
            ProbeStatus::Warn,
            "missing DISCORD_BOT_TOKEN (cannot probe)",
        );
    };
    let base = platform_base(
        config,
        env,
        label,
        &["api_base", "base_url"],
        "DISCORD_API_BASE",
        DEFAULT_DISCORD_BASE,
    );
    let request = ProbeRequest::get(format!("{base}/users/@me"))
        .header("Authorization", format!("Bot {token}"))
        .header("User-Agent", status_user_agent());
    let secrets = vec![token];
    let response = match execute_bounded(runner, request, timeout).await {
        Ok(response) => response,
        Err(error) => {
            return ProbeRow::new(label, ProbeStatus::Fail, error_detail(&error, &secrets));
        }
    };
    if (200..300).contains(&response.status) {
        let body = json_body(&response).unwrap_or(Value::Null);
        let username = body
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let detail = match username {
            Some(username) => format!("connected ({})", sanitize_detail(username, &secrets)),
            None => "connected".to_owned(),
        };
        ProbeRow::new(label, ProbeStatus::Ok, detail)
    } else if auth_rejected(response.status) {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("authentication failed (HTTP {})", response.status),
        )
    } else {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        )
    }
}

async fn probe_slack(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let label = "slack";
    let Some(token) = platform_secret(
        root,
        config,
        env,
        label,
        "SLACK_BOT_TOKEN",
        "slack",
        &["bot_token", "token"],
    ) else {
        return ProbeRow::new(
            label,
            ProbeStatus::Warn,
            "missing SLACK_BOT_TOKEN (cannot probe)",
        );
    };
    let base = platform_base(
        config,
        env,
        label,
        &["base_url", "api_base_url"],
        "SLACK_API_BASE_URL",
        DEFAULT_SLACK_BASE,
    );
    let request = ProbeRequest::post_json(format!("{base}/auth.test"), &serde_json::json!({}))
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", status_user_agent());
    let secrets = vec![token];
    let response = match execute_bounded(runner, request, timeout).await {
        Ok(response) => response,
        Err(error) => {
            return ProbeRow::new(label, ProbeStatus::Fail, error_detail(&error, &secrets));
        }
    };
    if (200..300).contains(&response.status) {
        let body = json_body(&response).unwrap_or(Value::Null);
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            let user = body
                .get("user")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let team = body
                .get("team")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let detail = match (user, team) {
                (Some(user), Some(team)) => format!(
                    "connected ({}, {})",
                    sanitize_detail(user, &secrets),
                    sanitize_detail(team, &secrets)
                ),
                (Some(user), None) => format!("connected ({})", sanitize_detail(user, &secrets)),
                (None, Some(team)) => format!("connected ({})", sanitize_detail(team, &secrets)),
                (None, None) => "connected".to_owned(),
            };
            ProbeRow::new(label, ProbeStatus::Ok, detail)
        } else {
            let code = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("request rejected");
            ProbeRow::new(
                label,
                ProbeStatus::Fail,
                format!("error: {}", sanitize_detail(code, &secrets)),
            )
        }
    } else if auth_rejected(response.status) {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("authentication failed (HTTP {})", response.status),
        )
    } else {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        )
    }
}

async fn probe_matrix(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let label = "matrix";
    let Some(token) = platform_secret(
        root,
        config,
        env,
        label,
        "MATRIX_ACCESS_TOKEN",
        "matrix",
        &["access_token"],
    ) else {
        return ProbeRow::new(
            label,
            ProbeStatus::Skip,
            "no MATRIX_ACCESS_TOKEN (password login not probed)",
        );
    };
    let homeserver = env_value(env, "MATRIX_HOMESERVER")
        .or_else(|| env_value(env, "MATRIX_HOMESERVER_URL"))
        .or_else(|| {
            platform_config_string(config, label, &["homeserver"])
                .map(|value| expand_placeholder(&value, env))
        })
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"));
    let Some(homeserver) = homeserver else {
        return ProbeRow::new(
            label,
            ProbeStatus::Warn,
            "missing MATRIX_HOMESERVER (cannot probe)",
        );
    };
    let url = format!(
        "{}/_matrix/client/v3/account/whoami",
        homeserver.trim_end_matches('/')
    );
    let request = ProbeRequest::get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", status_user_agent());
    let secrets = vec![token];
    let response = match execute_bounded(runner, request, timeout).await {
        Ok(response) => response,
        Err(error) => {
            return ProbeRow::new(label, ProbeStatus::Fail, error_detail(&error, &secrets));
        }
    };
    if (200..300).contains(&response.status) {
        let body = json_body(&response).unwrap_or(Value::Null);
        let user_id = body
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let detail = match user_id {
            Some(id) => format!("connected ({})", sanitize_detail(id, &secrets)),
            None => "connected".to_owned(),
        };
        ProbeRow::new(label, ProbeStatus::Ok, detail)
    } else if auth_rejected(response.status) {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("authentication failed (HTTP {})", response.status),
        )
    } else {
        ProbeRow::new(
            label,
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        )
    }
}

/// Run one bounded connection probe per configured platform. Platforms without a live probe
/// stay visible as skipped rows instead of disappearing from the report.
pub(crate) async fn probe_platforms(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    platforms: &[String],
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> Vec<ProbeRow> {
    let mut rows = Vec::new();
    for platform in platforms {
        let name = platform.trim().to_ascii_lowercase();
        let row = match name.as_str() {
            "" => continue,
            "telegram" => probe_telegram(root, config, env, runner, timeout).await,
            "discord" => probe_discord(root, config, env, runner, timeout).await,
            "slack" => probe_slack(root, config, env, runner, timeout).await,
            "matrix" => probe_matrix(root, config, env, runner, timeout).await,
            other => platform_skipped(other, "configured (no connection probe)"),
        };
        rows.push(row);
    }
    rows
}

/// Bounded LM Studio native `/api/v1/models` reachability probe used by `hermes status --full`'s
/// `API-Key Providers` section when LM Studio is the effective provider. The base URL follows
/// `model.base_url` -> `LM_BASE_URL` -> `http://127.0.0.1:1234/v1`; 401/403 is reported as auth
/// rejection, an empty model list as reachable (`0 model(s)`).
pub(crate) async fn probe_lmstudio(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeRow {
    let base = config_string(config, "model.base_url")
        .or_else(|| env_value(env, "LM_BASE_URL"))
        .unwrap_or_else(|| "http://127.0.0.1:1234/v1".to_owned());
    let base = base.trim().trim_end_matches('/').to_owned();
    let safe_base = sanitize_detail(&base, &[]);
    let api_key = env_value(env, "LM_API_KEY")
        .or_else(|| pool_secret(root, "lmstudio"))
        .unwrap_or_default();
    let unreachable = || {
        ProbeRow::new(
            "LM Studio",
            ProbeStatus::Fail,
            format!("unreachable at {safe_base}"),
        )
    };
    let Some(server_root) = hermes_providers::endpoint_probe::lmstudio_server_root(&base) else {
        return unreachable();
    };
    let mut request = ProbeRequest::get(format!("{server_root}/api/v1/models"))
        .header("User-Agent", status_user_agent());
    if !api_key.is_empty() {
        request = request.header("Authorization", format!("Bearer {api_key}"));
    }
    let timeout = timeout.min(Duration::from_secs_f64(1.5));
    match execute_bounded(runner, request, timeout).await {
        Ok(response) if auth_rejected(response.status) => ProbeRow::new(
            "LM Studio",
            ProbeStatus::Fail,
            "auth rejected \u{2014} set LM_API_KEY",
        ),
        Ok(response) if (200..300).contains(&response.status) => {
            let Some(payload) = json_body(&response) else {
                return unreachable();
            };
            let Some(models) =
                hermes_providers::endpoint_probe::parse_lmstudio_models_payload(&payload)
            else {
                return unreachable();
            };
            ProbeRow::new(
                "LM Studio",
                ProbeStatus::Ok,
                format!("reachable ({} model(s)) at {safe_base}", models.len()),
            )
        }
        Ok(_) | Err(_) => unreachable(),
    }
}

/// One configured API-key provider probed by `hermes status --deep` (the status section's
/// providers; upstream `doctor_connectivity._APIKEY_PROVIDERS` list, restricted to the rows the
/// status `API-Key Providers` section renders). `base_env` overrides the endpoint base URL so
/// tests/staging can point at a loopback server.
struct ApiKeyProviderSpec {
    label: &'static str,
    env_vars: &'static [&'static str],
    pool_provider: &'static str,
    default_url: &'static str,
    base_env: Option<&'static str>,
    supports_health_check: bool,
}

const APIKEY_PROBES: [ApiKeyProviderSpec; 6] = [
    ApiKeyProviderSpec {
        label: "Z.AI / GLM",
        env_vars: &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
        pool_provider: "zai",
        default_url: "https://api.z.ai/api/paas/v4/models",
        base_env: Some("GLM_BASE_URL"),
        supports_health_check: true,
    },
    ApiKeyProviderSpec {
        label: "Kimi / Moonshot",
        env_vars: &["KIMI_API_KEY"],
        pool_provider: "kimi-coding",
        default_url: "https://api.moonshot.ai/v1/models",
        base_env: Some("KIMI_BASE_URL"),
        supports_health_check: true,
    },
    ApiKeyProviderSpec {
        label: "StepFun Step Plan",
        env_vars: &["STEPFUN_API_KEY"],
        pool_provider: "stepfun",
        default_url: "https://api.stepfun.ai/step_plan/v1/models",
        base_env: Some("STEPFUN_BASE_URL"),
        supports_health_check: true,
    },
    ApiKeyProviderSpec {
        label: "MiniMax",
        env_vars: &["MINIMAX_API_KEY"],
        pool_provider: "minimax",
        default_url: "https://api.minimax.io/v1/models",
        base_env: Some("MINIMAX_BASE_URL"),
        supports_health_check: true,
    },
    ApiKeyProviderSpec {
        label: "MiniMax (China)",
        env_vars: &["MINIMAX_CN_API_KEY"],
        pool_provider: "minimax-cn",
        default_url: "https://api.minimaxi.com/v1/models",
        base_env: Some("MINIMAX_CN_BASE_URL"),
        supports_health_check: false,
    },
    ApiKeyProviderSpec {
        label: "DeepInfra",
        env_vars: &["DEEPINFRA_API_KEY"],
        pool_provider: "deepinfra",
        default_url: "https://api.deepinfra.com/v1/openai/models",
        base_env: Some("DEEPINFRA_BASE_URL"),
        supports_health_check: true,
    },
];

fn api_key_provider_secret(
    root: &Path,
    env: &ProfileEnv,
    spec: &ApiKeyProviderSpec,
) -> Option<String> {
    spec.env_vars
        .iter()
        .find_map(|name| env_value(env, name))
        .or_else(|| pool_secret(root, spec.pool_provider))
}

fn api_key_provider_url(env: &ProfileEnv, spec: &ApiKeyProviderSpec) -> String {
    let base = spec
        .base_env
        .and_then(|name| env_value(env, name))
        .filter(|base| base.starts_with("http://") || base.starts_with("https://"));
    match base {
        Some(base) => {
            let base = base.trim_end_matches('/');
            if base.ends_with("/models") {
                base.to_owned()
            } else {
                format!("{base}/models")
            }
        }
        None => spec.default_url.to_owned(),
    }
}

async fn probe_api_key_provider(
    root: &Path,
    env: &ProfileEnv,
    spec: &ApiKeyProviderSpec,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> Option<ProbeRow> {
    let key = api_key_provider_secret(root, env, spec)?;
    if !spec.supports_health_check {
        return Some(ProbeRow::new(
            spec.label,
            ProbeStatus::Ok,
            "configured (key present)",
        ));
    }
    let url = api_key_provider_url(env, spec);
    let request = ProbeRequest::get(url)
        .header("Authorization", format!("Bearer {key}"))
        .header("Accept", "application/json")
        .header("User-Agent", status_user_agent());
    let secrets = vec![key];
    let row = match execute_bounded(runner, request, timeout).await {
        Ok(response) if (200..300).contains(&response.status) => {
            ProbeRow::new(spec.label, ProbeStatus::Ok, "reachable")
        }
        Ok(response) if response.status == 401 => {
            ProbeRow::new(spec.label, ProbeStatus::Fail, "invalid API key")
        }
        Ok(response) if response.status == 403 => ProbeRow::new(
            spec.label,
            ProbeStatus::Fail,
            format!("access denied (HTTP {})", response.status),
        ),
        Ok(response) => ProbeRow::new(
            spec.label,
            ProbeStatus::Fail,
            format!("error (HTTP {})", response.status),
        ),
        Err(error) => ProbeRow::new(
            spec.label,
            ProbeStatus::Fail,
            error_detail(&error, &secrets),
        ),
    };
    Some(row)
}

/// Probe every configured API-key provider row for `hermes status --deep`, bounded by the shared
/// timeout and redaction pass. Unconfigured providers are omitted (the renderer keeps their
/// static `not configured` row).
pub(crate) async fn probe_apikey_providers(
    root: &Path,
    env: &ProfileEnv,
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> Vec<ProbeRow> {
    let mut rows = Vec::new();
    for spec in &APIKEY_PROBES {
        if let Some(row) = probe_api_key_provider(root, env, spec, runner, timeout).await {
            rows.push(row);
        }
    }
    rows
}

fn json_string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn oauth_state_has_refresh(state: &Value) -> bool {
    json_string_field(state, "refresh_token").is_some()
        || state
            .get("tokens")
            .and_then(|tokens| json_string_field(tokens, "refresh_token"))
            .is_some()
}

fn oauth_state_has_access(state: &Value) -> bool {
    ["access_token", "agent_key"]
        .iter()
        .any(|key| json_string_field(state, key).is_some())
        || state
            .get("tokens")
            .and_then(|tokens| json_string_field(tokens, "access_token"))
            .is_some()
}

fn oauth_pool_refresh_present(root: &Path, provider: &str) -> bool {
    read_auth_store(root)
        .and_then(|store| {
            store
                .get("credential_pool")?
                .get(provider)?
                .as_array()
                .cloned()
        })
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| json_string_field(entry, "refresh_token").is_some())
        })
}

fn oauth_expiry_expired(state: &Value, keys: &[&str], now_ms: i64) -> Option<bool> {
    for key in keys {
        if let Some(ms) = state.get(*key).and_then(Value::as_f64) {
            return Some(ms < now_ms as f64);
        }
        if let Some(text) = json_string_field(state, key)
            && let Ok(stamp) = chrono::DateTime::parse_from_rfc3339(text)
        {
            return Some(stamp.timestamp_millis() < now_ms);
        }
    }
    None
}

/// Read-only OAuth refresh readiness rows for `hermes status --deep`: reports token expiry and
/// refresh-token presence from the auth store/pool without ever swapping a refresh token.
pub(crate) fn oauth_refresh_rows(root: &Path) -> Vec<ProbeRow> {
    let store = read_auth_store(root).unwrap_or(Value::Null);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut rows = Vec::new();
    for (provider, label, expiry_keys) in [
        (
            "openai-codex",
            "OpenAI Codex",
            &["expires_at", "expires_at_ms"][..],
        ),
        ("qwen-oauth", "Qwen OAuth", &["expires_at_ms"][..]),
        (
            "minimax-oauth",
            "MiniMax OAuth",
            &["expires_at", "access_expires_at"][..],
        ),
        ("xai-oauth", "xAI OAuth", &["expires_at"][..]),
        (
            "nous",
            "Nous Portal",
            &["access_expires_at", "expires_at"][..],
        ),
    ] {
        let state = store
            .get("providers")
            .and_then(|providers| providers.get(provider))
            .cloned()
            .unwrap_or(Value::Null);
        let has_access = oauth_state_has_access(&state);
        let has_refresh =
            oauth_state_has_refresh(&state) || oauth_pool_refresh_present(root, provider);
        if !has_access && !has_refresh {
            rows.push(ProbeRow::new(label, ProbeStatus::Skip, "not logged in"));
            continue;
        }
        let expired = oauth_expiry_expired(&state, expiry_keys, now_ms);
        let grant_expiring = provider == "nous" && nous::grant_expiring(&state);
        let row = if expired == Some(true) {
            if has_refresh {
                ProbeRow::new(
                    label,
                    ProbeStatus::Warn,
                    "access token expired; refresh token present",
                )
            } else {
                ProbeRow::new(
                    label,
                    ProbeStatus::Fail,
                    "access token expired; no refresh token (re-login required)",
                )
            }
        } else if provider == "nous" && grant_expiring {
            ProbeRow::new(
                label,
                ProbeStatus::Warn,
                "device-code grant expires soon (re-login soon)",
            )
        } else if has_refresh {
            ProbeRow::new(label, ProbeStatus::Ok, "refresh token present")
        } else {
            ProbeRow::new(
                label,
                ProbeStatus::Warn,
                "no refresh token (re-login required)",
            )
        };
        rows.push(row);
    }
    rows
}

/// Complete local + optional deep probe report consumed by `status_cmd`.
#[derive(Clone, Debug)]
pub(crate) struct ProbeReport {
    pub openrouter: Option<String>,
    pub nous_identity: ProbeRow,
    pub nous_managed_tools: String,
    pub nous_entitlement: Option<String>,
    pub nous_gateway: ProbeRow,
    pub platforms: Vec<ProbeRow>,
    pub apikeys: Vec<ProbeRow>,
}

/// Local-only report for `hermes status --full` (no network I/O).
pub(crate) fn local_report(root: &Path, config: &Value, env: &ProfileEnv) -> ProbeReport {
    let nous = nous_local_state(root, config, env);
    ProbeReport {
        openrouter: None,
        nous_identity: nous.identity.clone(),
        nous_managed_tools: nous.managed_tools.clone(),
        nous_entitlement: nous.entitlement_message.clone(),
        nous_gateway: nous.gateway_skipped("not probed (run `hermes status --deep`)"),
        platforms: Vec::new(),
        apikeys: Vec::new(),
    }
}

/// Default deep report using the bounded HTTP runner and environment timeout.
pub(crate) async fn deep_report(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    platforms: &[String],
) -> ProbeReport {
    let timeout = probe_timeout();
    deep_report_with_runner(root, config, env, platforms, &HttpRunner, timeout).await
}

/// Deep report on an injected runner (deterministic tests and custom hosts).
pub(crate) async fn deep_report_with_runner(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
    platforms: &[String],
    runner: &dyn ProbeRunner,
    timeout: Duration,
) -> ProbeReport {
    let openrouter = probe_openrouter(root, env, runner, timeout).await;
    let nous = nous_local_state(root, config, env);
    let nous_gateway = probe_nous_gateway(&nous, runner, timeout).await;
    let platform_rows = probe_platforms(root, config, env, platforms, runner, timeout).await;
    let apikeys = probe_apikey_providers(root, env, runner, timeout).await;
    ProbeReport {
        openrouter: Some(openrouter),
        nous_identity: nous.identity.clone(),
        nous_managed_tools: nous.managed_tools.clone(),
        nous_entitlement: nous.entitlement_message.clone(),
        nous_gateway,
        platforms: platform_rows,
        apikeys,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct ScriptedRunner {
        requests: Mutex<Vec<ProbeRequest>>,
        replies: Mutex<VecDeque<Result<ProbeResponse, ProbeError>>>,
    }

    impl ScriptedRunner {
        fn with(replies: Vec<Result<ProbeResponse, ProbeError>>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
            }
        }

        fn requests(&self) -> Vec<ProbeRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ProbeRunner for ScriptedRunner {
        async fn execute(
            &self,
            request: ProbeRequest,
            _timeout: Duration,
        ) -> Result<ProbeResponse, ProbeError> {
            self.requests.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ProbeError::Transport("no scripted reply".to_owned())))
        }
    }

    fn ok(status: u16, body: Value) -> Result<ProbeResponse, ProbeError> {
        Ok(ProbeResponse {
            status,
            body: body.to_string(),
        })
    }

    fn profile(config: &str, env: &str, auth: Option<Value>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), config).unwrap();
        std::fs::write(dir.path().join(".env"), env).unwrap();
        if let Some(auth) = auth {
            std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
        }
        dir
    }

    #[test]
    fn timeout_configuration_is_clamped() {
        assert_eq!(
            clamp_timeout(Some(0.0)),
            Duration::from_secs_f64(DEFAULT_TIMEOUT_SECONDS)
        );
        assert_eq!(clamp_timeout(Some(f64::NAN)), Duration::from_secs(5));
        assert_eq!(clamp_timeout(Some(0.01)), Duration::from_millis(500));
        assert_eq!(clamp_timeout(Some(999.0)), Duration::from_secs(15));
        assert_eq!(clamp_timeout(Some(2.5)), Duration::from_millis(2500));
    }

    #[tokio::test]
    async fn platform_probes_issue_bounded_requests_and_redact_secrets() {
        let dir = profile(
            "{}",
            "TELEGRAM_BOT_TOKEN=123:telegram-secret\n\
             TELEGRAM_BASE_URL=http://telegram.loopback/bot\n\
             DISCORD_BOT_TOKEN=discord-secret\n\
             DISCORD_API_BASE=http://discord.loopback/api\n\
             SLACK_BOT_TOKEN=xoxb-slack-secret\n\
             SLACK_API_BASE_URL=http://slack.loopback/api\n\
             MATRIX_HOMESERVER=http://matrix.loopback\n\
             MATRIX_ACCESS_TOKEN=matrix-secret\n",
            None,
        );
        let config = doc::parse_document("{}").unwrap();
        let env = ProfileEnv::load(dir.path());
        let runner = ScriptedRunner::with(vec![
            ok(200, json!({"ok": true, "result": {"username": "loop_bot"}})),
            ok(401, json!({"message": "bad discord-secret"})),
            ok(200, json!({"ok": true, "team": "Team", "user": "hermes"})),
            ok(200, json!({"user_id": "@hermes:loopback"})),
            ok(200, json!({})),
        ]);
        let platforms: Vec<String> = ["telegram", "discord", "slack", "matrix", "irc"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let rows = probe_platforms(
            dir.path(),
            &config,
            &env,
            &platforms,
            &runner,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].label, "telegram");
        assert_eq!(rows[0].status, ProbeStatus::Ok);
        assert_eq!(rows[0].detail, "connected (@loop_bot)");
        assert_eq!(rows[1].status, ProbeStatus::Fail);
        assert!(
            rows[1].detail.contains("authentication failed"),
            "{}",
            rows[1].detail
        );
        assert!(!rows[1].rendered().contains("discord-secret"));
        assert_eq!(rows[2].status, ProbeStatus::Ok);
        assert!(rows[2].detail.contains("hermes"), "{}", rows[2].detail);
        assert_eq!(rows[3].status, ProbeStatus::Ok);
        assert!(
            rows[3].detail.contains("@hermes:loopback"),
            "{}",
            rows[3].detail
        );
        assert_eq!(rows[4].status, ProbeStatus::Skip);
        assert_eq!(rows[4].detail, "configured (no connection probe)");

        let requests = runner.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0].url,
            "http://telegram.loopback/bot123:telegram-secret/getMe"
        );
        assert_eq!(requests[1].url, "http://discord.loopback/api/users/@me");
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bot discord-secret")
        );
        assert_eq!(requests[2].method, "POST");
        assert_eq!(requests[2].url, "http://slack.loopback/api/auth.test");
        assert_eq!(
            requests[3].url,
            "http://matrix.loopback/_matrix/client/v3/account/whoami"
        );
        for row in &rows {
            let rendered = row.rendered();
            for secret in [
                "telegram-secret",
                "discord-secret",
                "xoxb-slack-secret",
                "matrix-secret",
            ] {
                assert!(!rendered.contains(secret), "{rendered}");
            }
        }
    }

    #[tokio::test]
    async fn transport_failures_are_timeout_classified_redacted_and_bounded() {
        let dir = profile(
            "{}",
            "OPENROUTER_API_KEY=sk-or-v1-openrouter-secret\n",
            None,
        );
        let env = ProfileEnv::load(dir.path());
        let long_message = format!(
            "connect failed for sk-or-v1-openrouter-secret and token=other-secret {}",
            "x".repeat(400)
        );
        let runner = ScriptedRunner::with(vec![Err(ProbeError::Transport(long_message))]);
        let detail = probe_openrouter(dir.path(), &env, &runner, Duration::from_secs(1)).await;
        assert!(detail.starts_with("error:"), "{detail}");
        assert!(!detail.contains("openrouter-secret"), "{detail}");
        assert!(!detail.contains("other-secret"), "{detail}");
        assert!(detail.len() <= MAX_DETAIL_CHARS + 3, "{}", detail.len());

        let runner = ScriptedRunner::with(vec![Err(ProbeError::Timeout)]);
        let detail = probe_openrouter(dir.path(), &env, &runner, Duration::from_secs(1)).await;
        assert_eq!(detail, "timed out");
    }

    #[tokio::test]
    async fn openrouter_probe_reports_statuses_and_skips_without_key() {
        let dir = profile("{}", "", None);
        let env = ProfileEnv::load(dir.path());
        let runner = ScriptedRunner::default();
        assert_eq!(
            probe_openrouter(dir.path(), &env, &runner, Duration::from_secs(1)).await,
            "no key configured"
        );
        assert!(runner.requests().is_empty());

        let dir = profile("{}", "OPENROUTER_API_KEY=sk-or-v1-key\n", None);
        let env = ProfileEnv::load(dir.path());
        let runner = ScriptedRunner::with(vec![ok(200, json!({"data": []}))]);
        assert_eq!(
            probe_openrouter(dir.path(), &env, &runner, Duration::from_secs(1)).await,
            "reachable"
        );
        let request = &runner.requests()[0];
        assert_eq!(request.url, DEFAULT_OPENROUTER_URL);
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| { name == "Authorization" && value == "Bearer sk-or-v1-key" })
        );

        let runner = ScriptedRunner::with(vec![ok(402, json!({}))]);
        assert_eq!(
            probe_openrouter(dir.path(), &env, &runner, Duration::from_secs(1)).await,
            "error (HTTP 402)"
        );
    }

    #[tokio::test]
    async fn nous_gateway_local_state_and_entitlement_probe() {
        let dir = profile(
            "web:\n  backend: nous\ntts:\n  provider: nous\n",
            "",
            Some(json!({
                "providers": {
                    "nous": {
                        "access_token": "nous-secret-token",
                        "portal_base_url": "https://portal.loopback"
                    }
                }
            })),
        );
        let config =
            doc::parse_document("web:\n  backend: nous\ntts:\n  provider: nous\n").unwrap();
        let env = ProfileEnv::load(dir.path());
        let state = nous_local_state(dir.path(), &config, &env);
        assert_eq!(state.identity.status, ProbeStatus::Ok);
        assert_eq!(state.identity.detail, "logged in");
        assert_eq!(state.managed_tools, "web, tts");
        let runner = ScriptedRunner::with(vec![ok(
            200,
            json!({"paid_service_access": true, "tool_access": {"enabled": true}}),
        )]);
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Ok);
        assert!(row.detail.contains("available"), "{}", row.detail);
        assert!(!row.rendered().contains("nous-secret-token"));
        let request = &runner.requests()[0];
        assert_eq!(request.url, "https://portal.loopback/api/oauth/account");
        assert!(request.headers.iter().any(|(name, value)| {
            name == "Authorization" && value == "Bearer nous-secret-token"
        }));

        let runner = ScriptedRunner::with(vec![ok(401, json!({"error": "bad"}))]);
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Fail);
        assert_eq!(row.detail, "authentication rejected (HTTP 401)");
        assert!(!row.rendered().contains("nous-secret-token"));

        let runner = ScriptedRunner::with(vec![ok(
            200,
            json!({"paid_service_access": false, "managed_tools": false}),
        )]);
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Warn);
        assert_eq!(row.detail, "not enabled for this account");

        let empty = profile("{}", "", None);
        let config = doc::parse_document("{}").unwrap();
        let env = ProfileEnv::load(empty.path());
        let state = nous_local_state(empty.path(), &config, &env);
        assert_eq!(state.identity.status, ProbeStatus::Skip);
        let runner = ScriptedRunner::default();
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Skip);
        assert_eq!(row.detail, "no Nous token configured");
        assert!(runner.requests().is_empty());
    }

    #[tokio::test]
    async fn nous_gateway_accepts_explicit_token_and_guest_connectors_token() {
        let dir = profile("{}", "TOOL_GATEWAY_USER_TOKEN=gateway-secret\n", None);
        let config = doc::parse_document("{}").unwrap();
        let env = ProfileEnv::load(dir.path());
        let state = nous_local_state(dir.path(), &config, &env);
        assert_eq!(state.identity.status, ProbeStatus::Ok);
        assert_eq!(state.identity.detail, "gateway token configured");
        let runner = ScriptedRunner::with(vec![ok(200, json!({"managed_tools": true}))]);
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Warn);
        assert!(
            row.detail.contains("entitlement not reported"),
            "{}",
            row.detail
        );

        let guest = profile(
            "{}",
            "",
            Some(json!({
                "providers": {
                    "nous": {
                        "auth_method": "anonymous",
                        "connectors_token": {"access_token": "guest-connectors-secret"}
                    }
                }
            })),
        );
        let env = ProfileEnv::load(guest.path());
        let state = nous_local_state(guest.path(), &config, &env);
        assert_eq!(state.identity.detail, "free tier");
        let runner = ScriptedRunner::with(vec![ok(
            200,
            json!({"tool_access": {"enabled": true, "coverage": {"fal": true}}}),
        )]);
        let row = probe_nous_gateway(&state, &runner, Duration::from_secs(1)).await;
        assert_eq!(row.status, ProbeStatus::Ok);
        let request = &runner.requests()[0];
        assert!(request.headers.iter().any(|(name, value)| {
            name == "Authorization" && value == "Bearer guest-connectors-secret"
        }));
    }

    #[tokio::test]
    async fn local_report_makes_no_requests_and_deep_report_uses_runner() {
        let dir = profile(
            "web:\n  backend: nous\n",
            "TOOL_GATEWAY_USER_TOKEN=token\nOPENROUTER_API_KEY=sk-or-v1-key\n",
            None,
        );
        let config = doc::parse_document("web:\n  backend: nous\n").unwrap();
        let env = ProfileEnv::load(dir.path());
        let local = local_report(dir.path(), &config, &env);
        assert!(local.openrouter.is_none());
        assert!(local.platforms.is_empty());
        assert_eq!(local.nous_gateway.status, ProbeStatus::Skip);
        assert!(local.nous_gateway.detail.contains("not probed"));

        let runner = ScriptedRunner::with(vec![
            ok(200, json!({"data": []})),
            ok(200, json!({"paid_service_access": true})),
        ]);
        let report = deep_report_with_runner(
            dir.path(),
            &config,
            &env,
            &[],
            &runner,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(report.openrouter.as_deref(), Some("reachable"));
        assert_eq!(report.nous_gateway.status, ProbeStatus::Ok);
        assert_eq!(report.platforms.len(), 0);
        assert_eq!(runner.requests().len(), 2);
    }

    struct PendingRunner;

    #[async_trait]
    impl ProbeRunner for PendingRunner {
        async fn execute(
            &self,
            _request: ProbeRequest,
            _timeout: Duration,
        ) -> Result<ProbeResponse, ProbeError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn pending_runner_is_bounded_by_the_probe_timeout() {
        let dir = profile(
            "{}",
            "OPENROUTER_API_KEY=sk-or-v1-key\nTOOL_GATEWAY_USER_TOKEN=gateway-token\n",
            None,
        );
        let env = ProfileEnv::load(dir.path());
        let runner = PendingRunner;
        let started = tokio::time::Instant::now();
        let detail = probe_openrouter(dir.path(), &env, &runner, Duration::from_millis(20)).await;
        assert_eq!(detail, "timed out");
        let config = doc::parse_document("{}").unwrap();
        let state = nous_local_state(dir.path(), &config, &env);
        let row = probe_nous_gateway(&state, &runner, Duration::from_millis(20)).await;
        assert_eq!(row.status, ProbeStatus::Fail);
        assert_eq!(row.detail, "timed out");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "probes must stop at the configured bound"
        );
    }

    #[tokio::test]
    async fn platform_config_and_pool_credentials_are_resolved_and_redacted() {
        let dir = profile(
            "platforms:\n  telegram:\n    token: config-token\n    base_url: http://telegram.config/bot\n  discord:\n    token: ${DISCORD_TOKEN}\n",
            "DISCORD_TOKEN=discord-env-secret\n",
            Some(json!({
                "credential_pool": {
                    "slack": [{"access_token": "slack-pool-secret"}]
                }
            })),
        );
        let config = doc::parse_document(
            "platforms:\n  telegram:\n    token: config-token\n    base_url: http://telegram.config/bot\n  discord:\n    token: ${DISCORD_TOKEN}\n",
        )
        .unwrap();
        let env = ProfileEnv::load(dir.path());
        let runner = ScriptedRunner::with(vec![
            ok(
                200,
                json!({"ok": true, "result": {"username": "config_bot"}}),
            ),
            ok(200, json!({"username": "config-user"})),
            ok(200, json!({"ok": true, "user": "hermes", "team": "Team"})),
        ]);
        let platforms: Vec<String> = ["telegram", "discord", "slack"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let rows = probe_platforms(
            dir.path(),
            &config,
            &env,
            &platforms,
            &runner,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, ProbeStatus::Ok);
        assert_eq!(rows[0].detail, "connected (@config_bot)");
        assert_eq!(rows[1].status, ProbeStatus::Ok);
        assert_eq!(rows[1].detail, "connected (config-user)");
        assert_eq!(rows[2].status, ProbeStatus::Ok);
        let requests = runner.requests();
        assert_eq!(
            requests[0].url,
            "http://telegram.config/botconfig-token/getMe"
        );
        assert_eq!(requests[1].url, "https://discord.com/api/v10/users/@me");
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bot discord-env-secret")
        );
        assert_eq!(
            requests[2]
                .headers
                .iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bearer slack-pool-secret")
        );
        for row in &rows {
            let rendered = row.rendered();
            for secret in ["config-token", "discord-env-secret", "slack-pool-secret"] {
                assert!(!rendered.contains(secret), "{rendered}");
            }
        }
    }

    struct LoopbackServer {
        base: String,
        handle: Option<std::thread::JoinHandle<Vec<String>>>,
    }

    impl LoopbackServer {
        fn start(replies: Vec<(u16, &'static str)>) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let mut requests = Vec::new();
                for (status, body) in replies {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut raw = Vec::new();
                    let mut buffer = [0u8; 2048];
                    loop {
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buffer[..read]);
                        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    requests.push(String::from_utf8_lossy(&raw).into_owned());
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
                requests
            });
            Self {
                base: format!("http://{address}"),
                handle: Some(handle),
            }
        }

        fn join(mut self) -> Vec<String> {
            self.handle.take().unwrap().join().unwrap()
        }
    }

    #[tokio::test]
    async fn loopback_http_runner_seam_reaches_all_deep_probes_and_redacts_tokens() {
        let server = LoopbackServer::start(vec![
            (200, r#"{"data": []}"#),
            (200, r#"{"paid_service_access": true}"#),
            (200, r#"{"ok": true, "result": {"username": "loop_bot"}}"#),
        ]);
        let env_text = format!(
            "OPENROUTER_API_KEY=sk-or-v1-loop-secret\n\
             HERMES_STATUS_OPENROUTER_URL={base}/openrouter/models\n\
             TOOL_GATEWAY_USER_TOKEN=gateway-loop-secret\n\
             HERMES_PORTAL_BASE_URL={base}/portal\n\
             TELEGRAM_BOT_TOKEN=123:telegram-loop-secret\n\
             TELEGRAM_BASE_URL={base}/bot\n",
            base = server.base
        );
        let dir = profile("web:\n  backend: nous\n", &env_text, None);
        let config = doc::parse_document("web:\n  backend: nous\n").unwrap();
        let env = ProfileEnv::load(dir.path());
        let platforms = vec!["telegram".to_owned()];
        let report = deep_report_with_runner(
            dir.path(),
            &config,
            &env,
            &platforms,
            &HttpRunner,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(report.openrouter.as_deref(), Some("reachable"));
        assert_eq!(report.nous_gateway.status, ProbeStatus::Ok);
        assert_eq!(report.platforms.len(), 1);
        assert_eq!(report.platforms[0].status, ProbeStatus::Ok);
        assert_eq!(report.platforms[0].detail, "connected (@loop_bot)");

        let rendered = format!(
            "{}\n{}\n{}",
            report.openrouter.as_deref().unwrap_or_default(),
            report.nous_gateway.rendered(),
            report
                .platforms
                .iter()
                .map(ProbeRow::rendered)
                .collect::<Vec<_>>()
                .join("\n")
        );
        for secret in [
            "sk-or-v1-loop-secret",
            "gateway-loop-secret",
            "telegram-loop-secret",
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
        }

        let requests = server.join();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[0].starts_with("GET /openrouter/models HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-or-v1-loop-secret"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("GET /portal/api/oauth/account HTTP/1.1"),
            "{}",
            requests[1]
        );
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer gateway-loop-secret"),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].starts_with("GET /bot123:telegram-loop-secret/getMe HTTP/1.1"),
            "{}",
            requests[2]
        );
    }

    #[tokio::test]
    async fn lmstudio_probe_reports_reachable_empty_auth_and_unreachable_rows() {
        let dir = tempfile::tempdir().unwrap();
        let config = doc::parse_document(
            "model:\n  provider: lmstudio\n  base_url: http://127.0.0.1:1234/v1\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "LM_API_KEY=lm-secret-key\nLM_BASE_URL=http://127.0.0.1:1234/v1\n",
        )
        .unwrap();
        let env = ProfileEnv::load(dir.path());

        let runner = ScriptedRunner::with(vec![Ok(ProbeResponse {
            status: 200,
            body: r#"{"models":[{"key":"llama-3"},{"key":"embed","type":"embedding"},{"id":"coder"}]}"#.to_owned(),
        })]);
        let row = probe_lmstudio(dir.path(), &config, &env, &runner, Duration::from_secs(5)).await;
        assert_eq!(row.status, ProbeStatus::Ok);
        assert_eq!(
            row.detail,
            "reachable (2 model(s)) at http://127.0.0.1:1234/v1"
        );
        let requests = runner.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "http://127.0.0.1:1234/api/v1/models");
        assert!(
            requests[0].headers.iter().any(|(name, value)| {
                name == "Authorization" && value == "Bearer lm-secret-key"
            })
        );

        let empty = ScriptedRunner::with(vec![Ok(ProbeResponse {
            status: 200,
            body: r#"{"models":[]}"#.to_owned(),
        })]);
        let row = probe_lmstudio(dir.path(), &config, &env, &empty, Duration::from_secs(5)).await;
        assert_eq!(row.status, ProbeStatus::Ok);
        assert_eq!(
            row.detail,
            "reachable (0 model(s)) at http://127.0.0.1:1234/v1"
        );

        let denied = ScriptedRunner::with(vec![Ok(ProbeResponse {
            status: 401,
            body: "{}".to_owned(),
        })]);
        let row = probe_lmstudio(dir.path(), &config, &env, &denied, Duration::from_secs(5)).await;
        assert_eq!(row.status, ProbeStatus::Fail);
        assert_eq!(row.detail, "auth rejected \u{2014} set LM_API_KEY");
        assert!(!row.rendered().contains("lm-secret-key"));

        let unreachable = ScriptedRunner::with(vec![Err(ProbeError::Timeout)]);
        let row = probe_lmstudio(
            dir.path(),
            &config,
            &env,
            &unreachable,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(row.status, ProbeStatus::Fail);
        assert_eq!(row.detail, "unreachable at http://127.0.0.1:1234/v1");
        assert!(!row.rendered().contains("lm-secret-key"));
    }

    #[tokio::test]
    async fn apikey_provider_probes_report_configured_rows_and_redact_secrets() {
        let dir = profile(
            "{}",
            "GLM_API_KEY=glm-probe-secret\n\
             GLM_BASE_URL=http://glm.loopback/v4\n\
             MINIMAX_CN_API_KEY=minimax-cn-secret\n\
             DEEPINFRA_API_KEY=deepinfra-secret\n\
             DEEPINFRA_BASE_URL=http://deepinfra.loopback/v1/openai\n",
            None,
        );
        let env = ProfileEnv::load(dir.path());
        let runner = ScriptedRunner::with(vec![
            ok(200, json!({"data": []})),
            Ok(ProbeResponse {
                status: 401,
                body: "bad deepinfra-secret".to_owned(),
            }),
        ]);
        let rows = probe_apikey_providers(dir.path(), &env, &runner, Duration::from_secs(1)).await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0].label, "Z.AI / GLM");
        assert_eq!(rows[0].status, ProbeStatus::Ok);
        assert_eq!(rows[0].detail, "reachable");
        assert_eq!(rows[1].label, "MiniMax (China)");
        assert_eq!(rows[1].detail, "configured (key present)");
        assert_eq!(rows[2].label, "DeepInfra");
        assert_eq!(rows[2].status, ProbeStatus::Fail);
        assert_eq!(rows[2].detail, "invalid API key");
        for row in &rows {
            assert!(!row.rendered().contains("secret"), "{row:?}");
        }
        let requests = runner.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].url, "http://glm.loopback/v4/models");
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer glm-probe-secret")
        );
        assert_eq!(
            requests[1].url,
            "http://deepinfra.loopback/v1/openai/models"
        );
    }

    #[test]
    fn oauth_refresh_rows_never_refresh_and_report_expiry_and_refresh_presence() {
        let dir = profile(
            "{}",
            "",
            Some(json!({
                "providers": {
                    "openai-codex": {"access_token": "expired-token", "refresh_token": "refresh-secret", "expires_at": "2000-01-01T00:00:00Z"},
                    "xai-oauth": {"access_token": "valid-token"},
                    "qwen-oauth": {"access_token": "expired-no-refresh", "expires_at_ms": 1}
                }
            })),
        );
        let before = std::fs::read(dir.path().join("auth.json")).unwrap();
        let rows = oauth_refresh_rows(dir.path());
        let by_label = |label: &str| {
            rows.iter()
                .find(|row| row.label == label)
                .unwrap_or_else(|| panic!("missing {label}: {rows:?}"))
        };
        assert_eq!(by_label("OpenAI Codex").status, ProbeStatus::Warn);
        assert_eq!(
            by_label("OpenAI Codex").detail,
            "access token expired; refresh token present"
        );
        assert_eq!(by_label("xAI OAuth").status, ProbeStatus::Warn);
        assert_eq!(
            by_label("xAI OAuth").detail,
            "no refresh token (re-login required)"
        );
        assert_eq!(by_label("Qwen OAuth").status, ProbeStatus::Fail);
        assert_eq!(by_label("MiniMax OAuth").status, ProbeStatus::Skip);
        for row in &rows {
            assert!(!row.rendered().contains("secret"), "{row:?}");
            assert!(!row.rendered().contains("expired-token"), "{row:?}");
        }
        assert_eq!(std::fs::read(dir.path().join("auth.json")).unwrap(), before);
    }
}
