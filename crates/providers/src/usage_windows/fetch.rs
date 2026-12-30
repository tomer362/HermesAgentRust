//! Built-in account-usage payload parsing and HTTP source (`agent/account_usage.py`).
//!
//! Pure parsers are shared by background cache warming and tests; the blocking HTTP source is
//! bounded (HTTPS or loopback HTTP only, no redirects, timeout) and injectable through
//! [`UsageJsonSource`]. Credential resolution is read-only: a background read never rotates,
//! refreshes or benches a credential.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hermes_config::credentials::ProfileEnv;
use serde_json::{Value, json};

use crate::catalog::normalize_provider;
use crate::pool::{Pool, Strategy};
use crate::usage_windows::{
    self, UsageSnapshot, UsageWindow, codex_principal_identity, parse_timestamp,
};

use super::warm::{UsageFetcher, UsageWarmRequest};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const ANTHROPIC_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const ANTHROPIC_UNAVAILABLE_REASON: &str =
    "Anthropic account limits are only available for OAuth-backed Claude accounts.";

/// Injectable JSON GET seam for account-usage APIs.
pub trait UsageJsonSource: Send + Sync {
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<Value, String>;
}

/// Default bounded blocking HTTP source (no redirects, HTTPS or loopback HTTP only).
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpUsageJsonSource;

fn url_allowed(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() == "https" {
        return parsed.host_str().is_some();
    }
    if parsed.scheme() != "http" {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

impl UsageJsonSource for HttpUsageJsonSource {
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<Value, String> {
        if !url_allowed(url) {
            return Err("usage API URL must be HTTPS or loopback HTTP".to_owned());
        }
        let timeout = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
            timeout_seconds
        } else {
            15.0
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(timeout))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "RequestError".to_owned())?;
        let mut request = client.get(url).header("Accept", "application/json");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().map_err(|error| {
            if error.is_timeout() {
                if error.is_connect() {
                    "ConnectTimeout".to_owned()
                } else {
                    "ReadTimeout".to_owned()
                }
            } else if error.is_connect() {
                "ConnectError".to_owned()
            } else if error.is_decode() {
                "JSONDecodeError".to_owned()
            } else {
                "RequestError".to_owned()
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "HTTPStatusError: HTTP {} {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            )
            .trim_end()
            .to_owned());
        }
        let body: Value = response.json().map_err(|_| "JSONDecodeError".to_owned())?;
        Ok(if body.is_null() { json!({}) } else { body })
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn number(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn title_case_slug(value: Option<&str>) -> Option<String> {
    let cleaned = value?.trim();
    if cleaned.is_empty() {
        return None;
    }
    let spaced = cleaned.replace(['_', '-'], " ");
    Some(
        spaced
            .split(' ')
            .map(|word| {
                let mut chars = word.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                })
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn reset_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(epoch) = trimmed.parse::<f64>() {
                return epoch
                    .is_finite()
                    .then(|| usage_windows::epoch_to_iso(epoch));
            }
            parse_timestamp(value)
                .map(usage_windows::epoch_to_iso)
                .or_else(|| Some(trimmed.to_owned()))
        }
        Value::Number(_) => parse_timestamp(value).map(usage_windows::epoch_to_iso),
        _ => None,
    }
}

fn usage_windows_from(
    source: &Value,
    mapping: &[(&str, &str, bool)],
    used_key: &str,
    reset_key: &str,
    fraction: bool,
) -> Vec<UsageWindow> {
    mapping
        .iter()
        .filter_map(|(key, label, model_scoped)| {
            let window = source.get(*key).filter(|window| window.is_object())?;
            let mut used = match window.get(used_key)? {
                Value::Number(number) => number.as_f64()?,
                Value::String(text) => text.trim().parse::<f64>().ok()?,
                _ => return None,
            };
            if !used.is_finite() {
                return None;
            }
            if fraction && used <= 1.0 {
                used *= 100.0;
            }
            Some(UsageWindow {
                label: (*label).to_owned(),
                used_percent: Some(used),
                resets_at: reset_text(window.get(reset_key)),
                scope: if *model_scoped {
                    "model".to_owned()
                } else {
                    "account".to_owned()
                },
                detail: None,
            })
        })
        .collect()
}

/// `_codex_backend_urls(...)[0]`: the Codex usage endpoint.
pub fn codex_usage_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let normalized = if trimmed.is_empty() {
        DEFAULT_CODEX_BASE_URL
    } else {
        trimmed
    };
    let normalized = normalized.strip_suffix("/codex").unwrap_or(normalized);
    let prefix = if normalized.contains("/backend-api") {
        "/wham"
    } else {
        "/api/codex"
    };
    format!("{normalized}{prefix}/usage")
}

fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .ok()
}

/// `codex_account_headers`: workspace headers decoded from the OAuth JWT.
pub fn codex_jwt_headers(token: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let Some(payload) = token.split('.').nth(1) else {
        return headers;
    };
    let Some(bytes) = decode_base64url(payload) else {
        return headers;
    };
    let Ok(claims) = serde_json::from_slice::<Value>(&bytes) else {
        return headers;
    };
    let auth = claims
        .get("https://api.openai.com/auth")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(account) = auth
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        headers.push(("ChatGPT-Account-ID".to_owned(), account.to_owned()));
    }
    let residency = ["chatgpt_data_residency", "chatgpt_compute_residency"]
        .iter()
        .find_map(|key| auth.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(residency) = residency {
        headers.push((
            "x-openai-internal-codex-residency".to_owned(),
            residency.to_owned(),
        ));
    }
    headers
}

/// Trusted non-secret Codex JWT principal (`codex:<account>:<sub>`), or `None`.
pub fn codex_snapshot_identity(token: &str) -> Option<String> {
    codex_principal_identity(token)
}

/// Parse a Codex usage payload (`/wham/usage` or `/api/codex/usage`).
pub fn parse_codex_usage_payload(payload: &Value, now: f64) -> UsageSnapshot {
    let rate_limit = payload
        .get("rate_limit")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let label = |key: &str, fallback: &str| -> String {
        match rate_limit
            .get(key)
            .and_then(|window| number(window, "limit_window_seconds"))
            .map(|seconds| seconds as i64)
        {
            Some(18_000) => "Session".to_owned(),
            Some(604_800) => "Weekly".to_owned(),
            _ => fallback.to_owned(),
        }
    };
    let primary = label("primary_window", "Session");
    let secondary = label("secondary_window", "Weekly");
    let mapping = [
        ("primary_window", primary.as_str(), false),
        ("secondary_window", secondary.as_str(), false),
    ];
    let windows = usage_windows_from(&rate_limit, &mapping, "used_percent", "reset_at", false);
    let mut details = Vec::new();
    let banked = payload
        .get("rate_limit_reset_credits")
        .and_then(|credits| number(credits, "available_count"))
        .map_or(0, |count| count as i64);
    if banked > 0 {
        details.push(format!(
            "You have {banked} reset{} banked - use /usage reset to activate",
            if banked == 1 { "" } else { "s" }
        ));
    }
    let credits = payload.get("credits").cloned().unwrap_or_else(|| json!({}));
    let has_credits = credits
        .get("has_credits")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_credits && let Some(balance) = number(&credits, "balance") {
        details.push(format!("Credits balance: ${balance:.2}"));
    } else if has_credits && credits.get("unlimited").and_then(Value::as_bool) == Some(true) {
        details.push("Credits balance: unlimited".to_owned());
    }
    UsageSnapshot {
        provider: "openai-codex".to_owned(),
        source: "usage_api".to_owned(),
        title: "Account limits".to_owned(),
        plan: title_case_slug(text(payload.get("plan_type")).as_deref()),
        fetched_at: Some(now),
        windows,
        details,
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
    }
}

/// `_is_oauth_token`.
pub fn is_anthropic_oauth_token(key: &str) -> bool {
    if key.is_empty()
        || ["sk-ant-api", "sk-ant-usr", "sk-ant-svc", "sk-ant-admin"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
    {
        return false;
    }
    ["sk-ant-", "eyJ", "cc-"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

/// Anthropic API-key snapshot (`unavailable_reason`, no windows).
pub fn anthropic_unavailable_snapshot(now: f64) -> UsageSnapshot {
    UsageSnapshot {
        provider: "anthropic".to_owned(),
        source: "oauth_usage_api".to_owned(),
        title: "Account limits".to_owned(),
        plan: None,
        fetched_at: Some(now),
        windows: Vec::new(),
        details: Vec::new(),
        unavailable_reason: Some(ANTHROPIC_UNAVAILABLE_REASON.to_owned()),
        identity: None,
        plan_usage: None,
    }
}

/// Parse an Anthropic OAuth usage payload.
pub fn parse_anthropic_usage_payload(payload: &Value, now: f64) -> UsageSnapshot {
    let windows = usage_windows_from(
        payload,
        &[
            ("five_hour", "Current session", false),
            ("seven_day", "Current week", false),
            ("seven_day_opus", "Opus week", true),
            ("seven_day_sonnet", "Sonnet week", true),
        ],
        "utilization",
        "resets_at",
        true,
    );
    let mut details = Vec::new();
    if let Some(extra) = payload.get("extra_usage")
        && extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
        && let (Some(used), Some(limit)) = (
            number(extra, "used_credits"),
            number(extra, "monthly_limit"),
        )
    {
        let currency = extra
            .get("currency")
            .and_then(Value::as_str)
            .filter(|currency| !currency.is_empty())
            .unwrap_or("USD");
        details.push(format!("Extra usage: {used:.2} / {limit:.2} {currency}"));
    }
    UsageSnapshot {
        provider: "anthropic".to_owned(),
        source: "oauth_usage_api".to_owned(),
        title: "Account limits".to_owned(),
        plan: None,
        fetched_at: Some(now),
        windows,
        details,
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
    }
}

fn data_block(value: &Value) -> Value {
    value.get("data").cloned().unwrap_or_else(|| json!({}))
}

/// Parse OpenRouter `/credits` and `/key` payloads into a usage snapshot.
pub fn parse_openrouter_usage_payload(credits: &Value, key: &Value, now: f64) -> UsageSnapshot {
    let credits = data_block(credits);
    let key = data_block(key);
    let balance = number(&credits, "total_credits").unwrap_or(0.0)
        - number(&credits, "total_usage").unwrap_or(0.0);
    let mut details = vec![format!("Credits balance: ${:.2}", balance.max(0.0))];
    let mut windows = Vec::new();
    let limit_reset = key
        .get("limit_reset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reset| !reset.is_empty());
    if let (Some(limit), Some(remaining)) = (number(&key, "limit"), number(&key, "limit_remaining"))
        && limit > 0.0
        && (0.0..=limit).contains(&remaining)
    {
        let mut parts = vec![format!("${remaining:.2} of ${limit:.2} remaining")];
        if let Some(reset) = limit_reset {
            parts.push(format!("resets {reset}"));
        }
        windows.push(UsageWindow {
            label: "API key quota".to_owned(),
            used_percent: Some((limit - remaining) / limit * 100.0),
            resets_at: None,
            scope: "account".to_owned(),
            detail: Some(parts.join(" \u{2022} ")),
        });
    }
    if let Some(usage) = number(&key, "usage") {
        let mut parts = vec![format!("API key usage: ${usage:.2} total")];
        for (name, label) in [
            ("usage_daily", "today"),
            ("usage_weekly", "this week"),
            ("usage_monthly", "this month"),
        ] {
            if let Some(value) = number(&key, name).filter(|value| *value > 0.0) {
                parts.push(format!("${value:.2} {label}"));
            }
        }
        details.push(parts.join(" \u{2022} "));
    }
    UsageSnapshot {
        provider: "openrouter".to_owned(),
        source: "credits_api".to_owned(),
        title: "Account limits".to_owned(),
        plan: None,
        fetched_at: Some(now),
        windows,
        details,
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
    }
}

fn profile_secret(root: &Path, name: &str) -> Option<String> {
    ProfileEnv::load(root)
        .resolve(name, |variable| std::env::var(variable).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn codex_singleton(root: &Path) -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(crate::pool::auth_path(root)).ok()?;
    let store: Value = serde_json::from_str(&text).ok()?;
    let tokens = store.get("providers")?.get("openai-codex")?.get("tokens")?;
    let access = tokens.get("access_token")?.as_str()?.trim().to_owned();
    if access.is_empty() {
        return None;
    }
    let account = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    Some((access, account))
}

fn anthropic_token(root: &Path, request: &UsageWarmRequest) -> Option<String> {
    if let Some(token) = request
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Some(token.to_owned());
    }
    for name in [
        "ANTHROPIC_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
    ] {
        if let Some(token) = profile_secret(root, name) {
            return Some(token);
        }
    }
    Pool::load(root, "anthropic", Strategy::FillFirst)
        .ok()
        .and_then(|pool| {
            pool.entries()
                .iter()
                .filter(|entry| entry.auth_type == "oauth" && entry.source != "claude_code")
                .map(|entry| entry.runtime_key().trim().to_owned())
                .find(|token| !token.is_empty())
        })
}

fn openrouter_credentials(root: &Path, request: &UsageWarmRequest) -> Option<(String, String)> {
    let token = request
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .or_else(|| profile_secret(root, "OPENROUTER_API_KEY"))
        .or_else(|| {
            Pool::load(root, "openrouter", Strategy::FillFirst)
                .ok()
                .and_then(|pool| {
                    pool.peek(crate::pool::now())
                        .map(|entry| entry.runtime_key().trim().to_owned())
                })
                .filter(|token| !token.is_empty())
        })?;
    let base = request
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| profile_secret(root, "OPENROUTER_BASE_URL"))
        .unwrap_or_else(|| OPENROUTER_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    Some((token, base))
}

/// `OpenCodeGoProfile.fetch_account_usage` payload (`/zen/go/v1/usage`): percent-based rolling,
/// weekly and monthly subscription windows.
pub fn parse_opencode_go_usage_payload(payload: &Value, now: f64) -> UsageSnapshot {
    let usage = payload
        .get("usage")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut windows = Vec::new();
    for (key, label) in [
        ("rolling", "Rolling window"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let Some(window) = usage.get(key).filter(|window| window.is_object()) else {
            continue;
        };
        let Some(percent) = match window.get("percent") {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|value| value.is_finite()) else {
            continue;
        };
        windows.push(UsageWindow {
            label: label.to_owned(),
            used_percent: Some(percent),
            resets_at: reset_text(window.get("resetsAt")),
            scope: "account".to_owned(),
            detail: None,
        });
    }
    UsageSnapshot {
        provider: "opencode-go".to_owned(),
        source: "go_usage_api".to_owned(),
        title: "Account limits".to_owned(),
        plan: None,
        fetched_at: Some(now),
        windows,
        details: Vec::new(),
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
    }
}

/// `opencode-go` usage URL: the literal `/zen/go/v1/usage` endpoint (callers may pass an
/// explicit base URL for loopback fixtures).
pub fn opencode_go_usage_url(base_url: Option<&str>) -> String {
    match base_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(base) => format!("{}/usage", base.trim_end_matches('/')),
        None => OPENCODE_GO_USAGE_URL.to_owned(),
    }
}

/// Production account-usage fetcher: resolves profile credentials read-only, calls the injected
/// JSON source and parses Codex/Anthropic/OpenRouter/Nous/OpenCode Go payloads.
pub struct BuiltinUsageFetcher {
    profile_root: PathBuf,
    source: Arc<dyn UsageJsonSource>,
}

impl BuiltinUsageFetcher {
    pub fn new(profile_root: impl Into<PathBuf>, source: Arc<dyn UsageJsonSource>) -> Self {
        Self {
            profile_root: profile_root.into(),
            source,
        }
    }

    pub fn with_http(profile_root: impl Into<PathBuf>) -> Self {
        Self::new(profile_root, Arc::new(HttpUsageJsonSource))
    }

    fn fetch_codex(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        let root = self.profile_root.as_path();
        let (token, account, base) = if let Some(token) = request
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            let base = request
                .base_url
                .clone()
                .or_else(|| profile_secret(root, "HERMES_CODEX_BASE_URL"))
                .unwrap_or_default();
            (token.to_owned(), None, base)
        } else if let Some((token, account)) = codex_singleton(root) {
            let base = request
                .base_url
                .clone()
                .or_else(|| profile_secret(root, "HERMES_CODEX_BASE_URL"))
                .unwrap_or_default();
            (token, account, base)
        } else {
            let (base, key, _) = crate::live_catalog::catalog_credentials(root, "openai-codex");
            if key.trim().is_empty() {
                return Ok(None);
            }
            (key, None, base)
        };
        let mut headers = vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Accept".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "codex-cli".to_owned()),
        ];
        headers.extend(codex_jwt_headers(&token));
        if let Some(account) = account {
            headers.retain(|(name, _)| name != "ChatGPT-Account-ID");
            headers.push(("ChatGPT-Account-ID".to_owned(), account));
        }
        let payload = self
            .source
            .get_json(&codex_usage_url(&base), &headers, 15.0)?;
        let mut snapshot = parse_codex_usage_payload(&payload, now);
        snapshot.identity = codex_snapshot_identity(&token);
        Ok(Some(snapshot))
    }

    fn fetch_anthropic(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        let Some(token) = anthropic_token(self.profile_root.as_path(), request) else {
            return Ok(None);
        };
        if !is_anthropic_oauth_token(&token) {
            return Ok(Some(anthropic_unavailable_snapshot(now)));
        }
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
            ("User-Agent".to_owned(), "claude-code/2.1.0".to_owned()),
        ];
        let payload = self.source.get_json(ANTHROPIC_USAGE_URL, &headers, 15.0)?;
        Ok(Some(parse_anthropic_usage_payload(&payload, now)))
    }

    fn fetch_openrouter(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        let Some((token, base)) = openrouter_credentials(self.profile_root.as_path(), request)
        else {
            return Ok(None);
        };
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        let credits = self
            .source
            .get_json(&format!("{base}/credits"), &headers, 10.0)?;
        let key = self
            .source
            .get_json(&format!("{base}/key"), &headers, 10.0)
            .unwrap_or_else(|_| json!({}));
        Ok(Some(parse_openrouter_usage_payload(&credits, &key, now)))
    }
}

impl BuiltinUsageFetcher {
    fn fetch_nous(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        crate::usage_windows::nous::fetch_nous_portal_snapshot(
            self.source.as_ref(),
            self.profile_root.as_path(),
            request,
            now,
        )
    }

    fn fetch_opencode_go(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        let root = self.profile_root.as_path();
        let token = request
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .or_else(|| profile_secret(root, "OPENCODE_GO_API_KEY"))
            .or_else(|| {
                Pool::load(root, "opencode-go", Strategy::FillFirst)
                    .ok()
                    .and_then(|pool| {
                        pool.peek(crate::pool::now())
                            .map(|entry| entry.runtime_key().trim().to_owned())
                    })
                    .filter(|token| !token.is_empty())
            });
        let Some(token) = token else {
            return Ok(None);
        };
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        let url = opencode_go_usage_url(request.base_url.as_deref());
        let payload = self.source.get_json(&url, &headers, 10.0)?;
        Ok(Some(parse_opencode_go_usage_payload(&payload, now)))
    }
}

impl UsageFetcher for BuiltinUsageFetcher {
    fn fetch(&self, request: &UsageWarmRequest, now: f64) -> Result<Option<UsageSnapshot>, String> {
        match normalize_provider(&request.provider).as_str() {
            "openai-codex" => self.fetch_codex(request, now),
            "anthropic" => self.fetch_anthropic(request, now),
            "openrouter" => self.fetch_openrouter(request, now),
            "nous" => self.fetch_nous(request, now),
            "opencode-go" => self.fetch_opencode_go(request, now),
            _ => Ok(None),
        }
    }
}
