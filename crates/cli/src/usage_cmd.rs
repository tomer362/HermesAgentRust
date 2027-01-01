//! `hermes usage` — the account rate-limit view.
//!
//! Ports `hermes_cli/subcommands/usage.py` (`cmd_usage`, `usage_snapshot_document`) over
//! `agent/account_usage.py` (`fetch_account_usage`, `render_account_usage_lines` and the Codex,
//! Anthropic and OpenRouter fetchers): the configured (or `--provider`) account's quota windows,
//! `--json`, one stderr line and exit 1 when nothing could be fetched.
//!
//! Credentials come from the environment/profile `.env`, the Codex singleton store and the
//! credential pool. Providers without a built-in fetcher fall back to the plugin host's
//! `fetch_account_usage` hook through an injectable runner seam (errors isolated by the host and
//! bounded aggregation in `usage_windows::hooks`).
//!
//! Gaps: the 401 refresh retries (Codex runtime resolver, Anthropic pool refresh) and the Claude Code
//! Keychain/file login remain unported.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Local, SecondsFormat, TimeZone, Utc};
use hermes_config::credentials;
use hermes_config::model::ModelConfig;
use hermes_providers::pool::{self, Pool, Strategy};
use hermes_providers::usage_windows::hooks::AccountUsageHookRunner;
use reqwest::Client;
use serde_json::{Value, json};

use crate::profiles;

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const ANTHROPIC_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Clone, Debug)]
struct Window {
    label: String,
    used_percent: Option<f64>,
    reset_at: Option<DateTime<FixedOffset>>,
    detail: Option<String>,
    scope: &'static str,
}

#[derive(Clone, Debug)]
struct Snapshot {
    provider: String,
    source: String,
    title: String,
    plan: Option<String>,
    fetched_at: DateTime<Utc>,
    windows: Vec<Window>,
    details: Vec<String>,
    unavailable_reason: Option<String>,
    identity: Option<String>,
    plan_usage: Option<Value>,
    usage_window: bool,
}

/// Why a fetch produced no snapshot (`on_error` in upstream).
#[derive(Debug)]
enum Failure {
    /// `UsageCredentialUnavailable`: credentials exist but every one is cooling down.
    CredentialUnavailable,
    /// `describe_fetch_error` text.
    Fetch(String),
}

fn snapshot(
    provider: &str,
    source: &'static str,
    windows: Vec<Window>,
    details: Vec<String>,
) -> Snapshot {
    Snapshot {
        provider: provider.to_owned(),
        source: source.to_owned(),
        title: "Account limits".to_owned(),
        plan: None,
        fetched_at: Utc::now(),
        windows,
        details,
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
        usage_window: false,
    }
}

/// Persist a successful `/usage` fetch into the profile cache (`remember_account_usage`), so a
/// later model-picker open can show the gauge without waiting on (or repeating) the usage API.
fn remember_snapshot(root: &Path, snapshot: &Snapshot) {
    if snapshot.windows.is_empty() {
        return;
    }
    let cached = hermes_providers::usage_windows::UsageSnapshot {
        provider: snapshot.provider.clone(),
        source: snapshot.source.clone(),
        title: snapshot.title.clone(),
        plan: snapshot.plan.clone(),
        fetched_at: Some(snapshot.fetched_at.timestamp_millis() as f64 / 1000.0),
        windows: snapshot
            .windows
            .iter()
            .map(|window| hermes_providers::usage_windows::UsageWindow {
                label: window.label.clone(),
                used_percent: window.used_percent,
                resets_at: window.reset_at.as_ref().map(isoformat),
                scope: window.scope.to_owned(),
                detail: window.detail.clone(),
            })
            .collect(),
        details: snapshot.details.clone(),
        unavailable_reason: snapshot.unavailable_reason.clone(),
        identity: snapshot.identity.clone(),
        plan_usage: snapshot.plan_usage.clone(),
    };
    let provider = snapshot.provider.clone();
    let identity = snapshot.identity.clone();
    hermes_providers::usage_windows::update_usage_cache(root, |cache| {
        cache.insert_provider(&provider, cached.clone());
        if let Some(identity) = identity {
            cache.insert_account(&provider, &identity, cached);
        }
    });
}

/// `resolve_requested_provider`: explicit, then `model.provider`, then `HERMES_INFERENCE_PROVIDER`.
fn resolve_requested_provider(requested: Option<&str>, config: &ModelConfig) -> String {
    let pick = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
    };
    pick(requested)
        .or_else(|| pick(config.provider.as_deref()))
        .or_else(|| pick(credentials::secret("HERMES_INFERENCE_PROVIDER").as_deref()))
        .unwrap_or_else(|| "auto".to_owned())
}

/// `has_account_usage`: whether the provider has a built-in fetcher.
fn has_account_usage(provider: &str) -> bool {
    matches!(
        provider,
        "openai-codex" | "anthropic" | "openrouter" | "nous" | "opencode-go"
    )
}

/// Fetch and print the account view. Returns the process exit code (0 success, 1 unavailable).
pub async fn run(root: &Path, requested: Option<&str>, json_output: bool) -> Result<i32> {
    run_with_hook_runner(root, requested, json_output, None).await
}

/// [`run`] with an injectable plugin usage-hook runner seam (tests pass a deterministic fake;
/// production loads the profile plugin host on demand).
pub(crate) async fn run_with_hook_runner(
    root: &Path,
    requested: Option<&str>,
    json_output: bool,
    hook_runner: Option<&dyn hermes_providers::usage_windows::hooks::AccountUsageHookRunner>,
) -> Result<i32> {
    let config = ModelConfig::parse_for_profile(root, &profiles::read_config(root)?)
        .context("read profile model settings")?;
    let provider = resolve_requested_provider(requested, &config);
    let fetched = match provider.as_str() {
        "openai-codex" => fetch_codex(root).await,
        "anthropic" => fetch_anthropic(root).await,
        "openrouter" => fetch_openrouter(root, &config).await,
        "nous" => fetch_nous(root).await,
        "opencode-go" => fetch_opencode_go(root, &config).await,
        _ => fetch_plugin_usage(root, &provider, hook_runner).await,
    };
    let snapshot = match fetched {
        Ok(Some(snapshot)) => snapshot,
        outcome => {
            let cause = match outcome {
                Err(Failure::CredentialUnavailable) => {
                    "every configured credential is cooling down or disabled".to_owned()
                }
                Err(Failure::Fetch(text)) => format!("the fetch failed: {text}"),
                _ if !has_account_usage(&provider) => {
                    "the provider has no usage endpoint".to_owned()
                }
                _ => "no credential is configured for it".to_owned(),
            };
            // stdout stays empty on failure; the one stderr line names the cause.
            eprintln!("No account usage available for provider '{provider}': {cause}.");
            return Ok(1);
        }
    };
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&snapshot_document(&snapshot))?
        );
    } else {
        println!("{}", render_lines(&snapshot).join("\n"));
    }
    remember_snapshot(root, &snapshot);
    Ok(0)
}

/// Python `datetime.isoformat()`: microseconds only when non-zero.
fn isoformat<Tz: TimeZone>(at: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let format = if at.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    at.to_rfc3339_opts(format, false)
}

fn snapshot_document(snapshot: &Snapshot) -> Value {
    json!({
        "provider": snapshot.provider,
        "source": snapshot.source,
        "title": snapshot.title,
        "plan": snapshot.plan,
        "fetched_at": isoformat(&snapshot.fetched_at),
        "windows": snapshot.windows.iter().map(|window| json!({
            "label": window.label,
            "used_percent": window.used_percent,
            "resets_at": window.reset_at.as_ref().map(isoformat),
            "detail": window.detail,
        })).collect::<Vec<_>>(),
        "details": snapshot.details,
        "unavailable_reason": snapshot.unavailable_reason,
    })
}

/// `_format_reset`: `in 2h 5m (2026-01-02 10:00 +02:00)`.
fn format_reset(at: &DateTime<FixedOffset>) -> String {
    let stamp = at.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z");
    let seconds = (at.with_timezone(&Utc) - Utc::now()).num_seconds();
    if seconds <= 0 {
        return format!("now ({stamp})");
    }
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    if hours >= 24 {
        format!("in {}d {}h ({stamp})", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("in {hours}h {minutes}m ({stamp})")
    } else {
        format!("in {minutes}m ({stamp})")
    }
}

fn render_bar(fraction: f64) -> String {
    const WIDTH: usize = 10;
    let value = fraction.clamp(0.0, 1.0);
    let mut filled = (value * WIDTH as f64).round() as usize;
    if value > 0.0 && filled == 0 {
        filled = 1;
    }
    if value < 1.0 && filled == WIDTH {
        filled = WIDTH - 1;
    }
    format!("[{}{}]", "|".repeat(filled), " ".repeat(WIDTH - filled))
}

fn format_percent_used(fraction: f64) -> String {
    let bp = (fraction.clamp(0.0, 1.0) * 10_000.0).round() as i64;
    if bp <= 0 {
        "0%".to_owned()
    } else if bp < 100 {
        "<1%".to_owned()
    } else {
        format!("{}%", bp / 100)
    }
}

fn reset_phrase(at: Option<&DateTime<FixedOffset>>) -> String {
    let Some(at) = at else {
        return "resets soon".to_owned();
    };
    let seconds = (at.with_timezone(&Utc) - Utc::now()).num_seconds();
    if seconds <= 0 {
        return "resets soon".to_owned();
    }
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3600;
    let minutes = seconds % 3600 / 60;
    if days > 0 {
        if hours > 0 {
            format!("resets in {days}d {hours}h")
        } else {
            format!("resets in {days}d")
        }
    } else if hours > 0 {
        format!("resets in {hours}h")
    } else if minutes > 0 {
        format!("resets in {minutes}m")
    } else {
        "resets soon".to_owned()
    }
}

/// `render_account_usage_lines` for the usage-window and plain layouts.
fn render_lines(snapshot: &Snapshot) -> Vec<String> {
    if snapshot.usage_window {
        let mut lines = match snapshot.plan.as_deref() {
            Some(plan) => vec![plan.to_owned()],
            None => vec![
                snapshot.title.clone(),
                format!("Provider: {}", snapshot.provider),
            ],
        };
        let width = snapshot
            .windows
            .iter()
            .map(|window| window.label.len())
            .max()
            .unwrap_or(0);
        for window in &snapshot.windows {
            let label = format!("{:<width$}", window.label, width = width);
            let mut line = match window.used_percent {
                None => format!("{label}  unavailable"),
                Some(used) => {
                    let fraction = (used / 100.0).clamp(0.0, 1.0);
                    format!(
                        "{label}  {}  {} used",
                        render_bar(fraction),
                        format_percent_used(fraction)
                    )
                }
            };
            if window.reset_at.is_some() {
                line.push_str(&format!(
                    "  \u{00b7}  {}",
                    reset_phrase(window.reset_at.as_ref())
                ));
            } else if let Some(detail) = &window.detail {
                line.push_str(&format!("  \u{00b7}  {detail}"));
            }
            lines.push(line);
        }
        lines.extend(snapshot.details.iter().cloned());
        if let Some(reason) = &snapshot.unavailable_reason {
            lines.push(format!("Unavailable: {reason}"));
        }
        return lines;
    }
    let plan = snapshot
        .plan
        .as_deref()
        .map(|plan| format!(" ({plan})"))
        .unwrap_or_default();
    let mut lines = vec![
        format!("\u{1f4c8} {}", snapshot.title),
        format!("Provider: {}{plan}", snapshot.provider),
    ];
    for window in &snapshot.windows {
        let mut line = match window.used_percent {
            None => format!("{}: unavailable", window.label),
            Some(used) => format!(
                "{}: {}% remaining ({}% used)",
                window.label,
                round_half_even(100.0 - used).max(0.0),
                round_half_even(used).max(0.0)
            ),
        };
        if let Some(reset) = &window.reset_at {
            line.push_str(&format!(" \u{2022} resets {}", format_reset(reset)));
        } else if let Some(detail) = &window.detail {
            line.push_str(&format!(" \u{2022} {detail}"));
        }
        lines.push(line);
    }
    lines.extend(snapshot.details.iter().cloned());
    if let Some(reason) = &snapshot.unavailable_reason {
        lines.push(format!("Unavailable: {reason}"));
    }
    lines
}

/// Python's `round()` (banker's rounding on exact halves), as an integer-valued float.
fn round_half_even(value: f64) -> f64 {
    let floor = value.floor();
    if (value - floor - 0.5).abs() < f64::EPSILON {
        if floor % 2.0 == 0.0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        value.round()
    }
}

/// `_parse_dt`: epoch numbers, ISO strings (a trailing `Z` is UTC, naive reads as UTC).
fn parse_dt(value: &Value) -> Option<DateTime<FixedOffset>> {
    match value {
        Value::Number(number) => {
            let seconds = number.as_f64()?;
            Utc.timestamp_micros((seconds * 1e6) as i64)
                .single()
                .map(|at| at.fixed_offset())
        }
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let text = text
                .strip_suffix('Z')
                .map_or_else(|| text.to_owned(), |head| format!("{head}+00:00"));
            DateTime::parse_from_rfc3339(&text.replacen(' ', "T", 1))
                .ok()
                .or_else(|| {
                    chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M:%S%.f")
                        .or_else(|_| {
                            chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S%.f")
                        })
                        .ok()
                        .map(|naive| Utc.from_utc_datetime(&naive).fixed_offset())
                })
        }
        _ => None,
    }
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(|value| match value {
        Value::Number(number) => number.as_f64(),
        _ => None,
    })
}

/// `_title_case_slug`.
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

/// `_usage_windows`.
fn usage_windows(
    source: &Value,
    mapping: &[(&str, &str)],
    used_key: &str,
    reset_key: &str,
    fraction: bool,
) -> Vec<Window> {
    mapping
        .iter()
        .filter_map(|(key, label)| {
            let window = source.get(key).filter(|window| window.is_object())?;
            // Upstream `float(used)`: numeric strings count as well as numbers.
            let mut used = match window.get(used_key)? {
                Value::Number(number) => number.as_f64()?,
                Value::String(text) => text.trim().parse::<f64>().ok()?,
                _ => return None,
            };
            if fraction && used <= 1.0 {
                used *= 100.0;
            }
            Some(Window {
                label: (*label).to_owned(),
                used_percent: Some(used),
                reset_at: window.get(reset_key).and_then(parse_dt),
                detail: None,
                scope: "account",
            })
        })
        .collect()
}

fn client(seconds: u64) -> Result<Client, Failure> {
    Client::builder()
        .timeout(Duration::from_secs(seconds))
        .build()
        .map_err(|error| Failure::Fetch(transport_name(&error).to_owned()))
}

/// `describe_fetch_error` for transport errors: the class name only.
fn transport_name(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        if error.is_connect() {
            "ConnectTimeout"
        } else {
            "ReadTimeout"
        }
    } else if error.is_connect() {
        "ConnectError"
    } else if error.is_decode() {
        "JSONDecodeError"
    } else {
        "RequestError"
    }
}

async fn get_json(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<Value, Failure> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| Failure::Fetch(transport_name(&error).to_owned()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Failure::Fetch(
            format!(
                "HTTPStatusError: HTTP {} {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            )
            .trim_end()
            .to_owned(),
        ));
    }
    let body = response
        .json::<Value>()
        .await
        .map_err(|error| Failure::Fetch(transport_name(&error).to_owned()))?;
    Ok(if body.is_null() { json!({}) } else { body })
}

// ---- credential sources ------------------------------------------------------------------

/// The first pool entry a request would use, read-only (`_available_entries(refresh=False)`).
fn pool_pick(root: &Path, provider: &str) -> Result<Option<pool::Credential>, Failure> {
    let pool = Pool::load(root, provider, Strategy::FillFirst)
        .map_err(|error| Failure::Fetch(format!("{}", error.kind())))?;
    if pool.is_empty() {
        return Ok(None);
    }
    pool.peek(pool::now())
        .cloned()
        .map(Some)
        .ok_or(Failure::CredentialUnavailable)
}

fn codex_singleton(root: &Path) -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(pool::auth_path(root)).ok()?;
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

/// URL-safe base64 without a dependency; `None` on any invalid character.
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for ch in text.trim_end_matches('=').chars() {
        let value = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '-' | '+' => 62,
            '_' | '/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `codex_account_headers`: workspace headers decoded from the OAuth JWT.
fn codex_jwt_headers(token: &str) -> Vec<(String, String)> {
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

/// `_codex_backend_urls(...)[0]`: the usage endpoint.
fn codex_usage_url(base_url: &str) -> String {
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

async fn fetch_codex(root: &Path) -> Result<Option<Snapshot>, Failure> {
    let env_base = credentials::secret("HERMES_CODEX_BASE_URL");
    let (token, base, account) = if let Some((token, account)) = codex_singleton(root) {
        (token, env_base.unwrap_or_default(), account)
    } else {
        let Some(entry) = pool_pick(root, "openai-codex")? else {
            return Ok(None);
        };
        let base = env_base
            .or_else(|| entry.base_url.clone())
            .unwrap_or_default();
        (entry.runtime_key().to_owned(), base, None)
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
    let payload = get_json(&client(15)?, &codex_usage_url(&base), &headers).await?;
    let rate_limit = payload
        .get("rate_limit")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Windows are labelled by their published duration, not response position (#65387).
    let label = |key: &str, fallback: &'static str| -> &'static str {
        match rate_limit
            .get(key)
            .and_then(|window| number(window, "limit_window_seconds"))
            .map(|seconds| seconds as i64)
        {
            Some(18_000) => "Session",
            Some(604_800) => "Weekly",
            _ => fallback,
        }
    };
    let mapping = [
        ("primary_window", label("primary_window", "Session")),
        ("secondary_window", label("secondary_window", "Weekly")),
    ];
    let windows = usage_windows(&rate_limit, &mapping, "used_percent", "reset_at", false);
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
    let mut result = snapshot("openai-codex", "usage_api", windows, details);
    result.plan = title_case_slug(payload.get("plan_type").and_then(Value::as_str));
    result.identity = hermes_providers::usage_windows::fetch::codex_snapshot_identity(&token);
    Ok(Some(result))
}

fn from_provider_snapshot(snapshot: hermes_providers::usage_windows::UsageSnapshot) -> Snapshot {
    let fetched_at = snapshot
        .fetched_at
        .and_then(|epoch| Utc.timestamp_opt(epoch as i64, 0).single())
        .unwrap_or_else(Utc::now);
    let source = if snapshot.source.trim().is_empty() {
        "portal-account".to_owned()
    } else {
        snapshot.source.clone()
    };
    let usage_window = hermes_providers::usage_windows::nous::snapshot_is_usage_window(&snapshot);
    Snapshot {
        provider: snapshot.provider,
        source,
        title: snapshot.title,
        plan: snapshot.plan,
        fetched_at,
        windows: snapshot
            .windows
            .into_iter()
            .map(|window| Window {
                label: window.label,
                used_percent: window.used_percent,
                reset_at: window
                    .resets_at
                    .as_deref()
                    .and_then(|text| parse_dt(&json!(text))),
                detail: window.detail,
                scope: match window.scope.as_str() {
                    "model" => "model",
                    _ => "account",
                },
            })
            .collect(),
        details: snapshot.details,
        unavailable_reason: snapshot.unavailable_reason,
        identity: snapshot.identity,
        plan_usage: snapshot.plan_usage,
        usage_window,
    }
}

fn nous_login_state(root: &Path) -> (Option<String>, Option<String>) {
    let state = hermes_providers::oauth::store::load_provider_state(root, "nous");
    let token = state.as_ref().and_then(|state| {
        state
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                state
                    .get("tokens")
                    .and_then(|tokens| tokens.get("access_token"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned)
            })
    });
    let portal = state
        .as_ref()
        .and_then(|state| state.get("portal_base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned());
    (token, portal)
}

async fn fetch_nous(root: &Path) -> Result<Option<Snapshot>, Failure> {
    let (state_token, stored_portal) = nous_login_state(root);
    let token = state_token.or_else(|| {
        pool_pick(root, "nous")
            .ok()
            .flatten()
            .filter(|entry| entry.auth_type == pool::AUTH_TYPE_OAUTH)
            .map(|entry| entry.access_token.trim().to_owned())
            .filter(|token| !token.is_empty())
    });
    let Some(token) = token else {
        return Ok(None);
    };
    let portal = credentials::secret("HERMES_PORTAL_BASE_URL")
        .or_else(|| credentials::secret("NOUS_PORTAL_BASE_URL"))
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty())
        .or(stored_portal)
        .unwrap_or_else(|| "https://portal.nousresearch.com".to_owned());
    let headers = [
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    let payload = get_json(
        &client(8)?,
        &format!("{portal}/api/oauth/account"),
        &headers,
    )
    .await?;
    if let Some(error) = payload
        .get("error")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        return Err(Failure::Fetch(error.trim().to_owned()));
    }
    let now = Utc::now().timestamp_millis() as f64 / 1000.0;
    let snapshot =
        hermes_providers::usage_windows::nous::build_nous_credits_snapshot(&payload, true, now)
            .map(from_provider_snapshot);
    Ok(snapshot)
}

async fn fetch_opencode_go(root: &Path, config: &ModelConfig) -> Result<Option<Snapshot>, Failure> {
    let token = credentials::secret("OPENCODE_GO_API_KEY").or_else(|| {
        pool_pick(root, "opencode-go")
            .ok()
            .flatten()
            .map(|entry| entry.runtime_key().trim().to_owned())
            .filter(|token| !token.is_empty())
    });
    let Some(token) = token else {
        return Ok(None);
    };
    let configured_for_go = config
        .provider
        .as_deref()
        .map(|provider| provider.trim().to_ascii_lowercase())
        .is_none_or(|provider| provider.is_empty() || provider == "opencode-go");
    let base = config
        .base_url
        .as_deref()
        .filter(|_| configured_for_go)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| credentials::secret("OPENCODE_GO_BASE_URL"));
    let url = hermes_providers::usage_windows::fetch::opencode_go_usage_url(base.as_deref());
    let headers = [
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    let payload = get_json(&client(10)?, &url, &headers).await?;
    let now = Utc::now().timestamp_millis() as f64 / 1000.0;
    let snapshot =
        hermes_providers::usage_windows::fetch::parse_opencode_go_usage_payload(&payload, now);
    Ok(Some(from_provider_snapshot(snapshot)))
}

fn plugin_route_credentials(root: &Path, provider: &str) -> (Option<String>, Option<String>) {
    let (base_url, key, _) = hermes_providers::live_catalog::catalog_credentials(root, provider);
    let mut base =
        (!base_url.trim().is_empty()).then(|| base_url.trim().trim_end_matches('/').to_owned());
    let mut key = (!key.trim().is_empty()).then(|| key.trim().to_owned());
    if let Some(profile) = hermes_providers::registry::plugin_profile(provider) {
        if base.is_none() {
            base = Some(profile.base_url.clone());
        }
        if key.is_none()
            && let Some(env) = profile.key_env.as_deref()
        {
            let env_loader = hermes_config::credentials::ProfileEnv::load(root);
            key = env_loader
                .resolve(env, |variable| std::env::var(variable).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
        }
    }
    (base, key)
}

fn plugin_error_name(text: &str) -> String {
    let head = text.trim().split(':').next().unwrap_or("").trim();
    if head.is_empty() {
        "PluginUsageHookError".to_owned()
    } else {
        head.chars().take(80).collect()
    }
}

struct PluginHostUsageHooks {
    host: std::sync::Arc<hermes_tools::plugins::PluginHost>,
}

#[async_trait::async_trait]
impl hermes_providers::usage_windows::hooks::AccountUsageHookRunner for PluginHostUsageHooks {
    async fn fetch_account_usage(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        Ok(self
            .host
            .fetch_account_usage_hook(provider, base_url, api_key)
            .await)
    }
}

async fn fetch_plugin_usage(
    root: &Path,
    provider: &str,
    hook_runner: Option<&dyn hermes_providers::usage_windows::hooks::AccountUsageHookRunner>,
) -> Result<Option<Snapshot>, Failure> {
    let (base_url, api_key) = plugin_route_credentials(root, provider);
    let results = if let Some(runner) = hook_runner {
        runner
            .fetch_account_usage(provider, base_url.as_deref(), api_key.as_deref())
            .await
            .map_err(|error| Failure::Fetch(plugin_error_name(&error)))?
    } else {
        let Ok(host) = hermes_tools::plugins::PluginHost::load_profile(root).await else {
            return Ok(None);
        };
        let host = std::sync::Arc::new(host);
        let runner = PluginHostUsageHooks {
            host: std::sync::Arc::clone(&host),
        };
        let results = runner
            .fetch_account_usage(provider, base_url.as_deref(), api_key.as_deref())
            .await
            .map_err(Failure::Fetch)?;
        host.shutdown().await;
        results
    };
    let now = Utc::now().timestamp_millis() as f64 / 1000.0;
    let snapshot =
        hermes_providers::usage_windows::hooks::aggregate_hook_results(&results, provider, now);
    Ok(snapshot.map(from_provider_snapshot))
}

/// `_is_oauth_token`.
fn is_oauth_token(key: &str) -> bool {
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

async fn fetch_anthropic(root: &Path) -> Result<Option<Snapshot>, Failure> {
    let env_token = [
        "ANTHROPIC_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
    ]
    .iter()
    .find_map(|name| credentials::secret(name));
    let token = match env_token {
        Some(token) => Some(token),
        // The pool's OAuth entries only; the borrowed `claude_code` row is skipped.
        None => Pool::load(root, "anthropic", Strategy::FillFirst)
            .ok()
            .and_then(|pool| {
                pool.entries()
                    .iter()
                    .filter(|entry| entry.auth_type == "oauth" && entry.source != "claude_code")
                    .map(|entry| entry.access_token.trim().to_owned())
                    .find(|token| !token.is_empty())
            }),
    };
    let Some(token) = token else {
        return Ok(None);
    };
    if !is_oauth_token(&token) {
        let mut result = snapshot("anthropic", "oauth_usage_api", Vec::new(), Vec::new());
        result.unavailable_reason = Some(
            "Anthropic account limits are only available for OAuth-backed Claude accounts."
                .to_owned(),
        );
        return Ok(Some(result));
    }
    let headers = [
        ("Authorization", format!("Bearer {token}")),
        ("Accept", "application/json".to_owned()),
        ("Content-Type", "application/json".to_owned()),
        ("anthropic-beta", "oauth-2025-04-20".to_owned()),
        ("User-Agent", "claude-code/2.1.0".to_owned()),
    ]
    .map(|(name, value)| (name.to_owned(), value))
    .to_vec();
    let payload = get_json(&client(15)?, ANTHROPIC_USAGE_URL, &headers).await?;
    let mut windows = usage_windows(
        &payload,
        &[
            ("five_hour", "Current session"),
            ("seven_day", "Current week"),
            ("seven_day_opus", "Opus week"),
            ("seven_day_sonnet", "Sonnet week"),
        ],
        "utilization",
        "resets_at",
        true,
    );
    for window in &mut windows {
        if matches!(window.label.as_str(), "Opus week" | "Sonnet week") {
            window.scope = "model";
        }
    }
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
    Ok(Some(snapshot(
        "anthropic",
        "oauth_usage_api",
        windows,
        details,
    )))
}

/// OpenRouter credits and API-key quota.
async fn fetch_openrouter(root: &Path, config: &ModelConfig) -> Result<Option<Snapshot>, Failure> {
    let token = credentials::secret("OPENROUTER_API_KEY").or_else(|| {
        pool_pick(root, "openrouter")
            .ok()
            .flatten()
            .map(|entry| entry.runtime_key().to_owned())
    });
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    let configured_for_openrouter = config
        .provider
        .as_deref()
        .map(|provider| provider.trim().to_ascii_lowercase())
        .is_none_or(|provider| provider.is_empty() || provider == "openrouter");
    let base = config
        .base_url
        .as_deref()
        .filter(|_| configured_for_openrouter)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| credentials::secret("OPENROUTER_BASE_URL"))
        .unwrap_or_else(|| OPENROUTER_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    let client = client(10)?;
    let headers = vec![
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    let data = |body: Value| body.get("data").cloned().unwrap_or_else(|| json!({}));
    let credits = data(get_json(&client, &format!("{base}/credits"), &headers).await?);
    let key = match get_json(&client, &format!("{base}/key"), &headers).await {
        Ok(body) => data(body),
        Err(_) => json!({}),
    };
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
        windows.push(Window {
            label: "API key quota".to_owned(),
            used_percent: Some((limit - remaining) / limit * 100.0),
            reset_at: None,
            detail: Some(parts.join(" \u{2022} ")),
            scope: "account",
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
    Ok(Some(snapshot(
        "openrouter",
        "credits_api",
        windows,
        details,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_urls_follow_the_path_style_split() {
        assert_eq!(
            codex_usage_url(""),
            "https://chatgpt.com/backend-api/wham/usage"
        );
        assert_eq!(
            codex_usage_url("http://127.0.0.1:9/codex/"),
            "http://127.0.0.1:9/api/codex/usage"
        );
    }

    #[test]
    fn oauth_token_shapes() {
        assert!(is_oauth_token("sk-ant-oat01-x"));
        assert!(is_oauth_token("eyJhbGci"));
        assert!(!is_oauth_token("sk-ant-api03-x"));
        assert!(!is_oauth_token(""));
    }

    #[test]
    fn plan_slugs_title_case() {
        assert_eq!(
            title_case_slug(Some("pro_lite")).as_deref(),
            Some("Pro Lite")
        );
        assert_eq!(title_case_slug(Some("  ")), None);
    }

    #[test]
    fn reset_parsing_accepts_z_epoch_and_offsets() {
        let z = parse_dt(&json!("2030-01-01T00:00:00Z")).unwrap();
        assert_eq!(isoformat(&z), "2030-01-01T00:00:00+00:00");
        let epoch = parse_dt(&json!(1_900_000_000)).unwrap();
        assert_eq!(epoch.timestamp(), 1_900_000_000);
        assert!(parse_dt(&json!("nonsense")).is_none());
    }

    #[test]
    fn window_percentages_accept_numeric_strings() {
        let source =
            json!({"five_hour": {"utilization": "0.5"}, "seven_day": {"utilization": "abc"}});
        let windows = usage_windows(
            &source,
            &[("five_hour", "A"), ("seven_day", "B")],
            "utilization",
            "resets_at",
            true,
        );
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(50.0));
    }

    #[test]
    fn percentages_round_half_even() {
        assert_eq!(round_half_even(12.5), 12.0);
        assert_eq!(round_half_even(13.5), 14.0);
    }

    struct FakeUsageHookRunner;

    #[async_trait::async_trait]
    impl hermes_providers::usage_windows::hooks::AccountUsageHookRunner for FakeUsageHookRunner {
        async fn fetch_account_usage(
            &self,
            provider: &str,
            _base_url: Option<&str>,
            _api_key: Option<&str>,
        ) -> Result<Vec<Value>, String> {
            Ok(vec![
                json!({"windows": [{"label": "", "used_percent": 50}]}),
                json!({
                    "provider": provider,
                    "source": "plugin_usage_api",
                    "title": "Plugin limits",
                    "plan": "Pro",
                    "windows": [{
                        "label": "Weekly",
                        "used_percent": 42.0,
                        "resets_at": "2030-01-01T00:00:00Z",
                        "scope": "account"
                    }],
                    "details": ["Plugin detail"]
                }),
            ])
        }
    }

    struct FailingUsageHookRunner;

    #[async_trait::async_trait]
    impl hermes_providers::usage_windows::hooks::AccountUsageHookRunner for FailingUsageHookRunner {
        async fn fetch_account_usage(
            &self,
            _provider: &str,
            _base_url: Option<&str>,
            _api_key: Option<&str>,
        ) -> Result<Vec<Value>, String> {
            Err("RuntimeError: secret-token-free-cause".to_owned())
        }
    }

    #[tokio::test]
    async fn plugin_usage_hook_fallback_aggregates_snapshot_through_injected_runner() {
        let temp = tempfile::tempdir().unwrap();
        let runner = FakeUsageHookRunner;
        let snapshot = fetch_plugin_usage(temp.path(), "plugin-usage", Some(&runner))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.provider, "plugin-usage");
        assert_eq!(snapshot.source, "plugin_usage_api");
        assert_eq!(snapshot.plan.as_deref(), Some("Pro"));
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].label, "Weekly");
        assert_eq!(snapshot.windows[0].used_percent, Some(42.0));
        assert!(snapshot.windows[0].reset_at.is_some());
        assert_eq!(snapshot.details, ["Plugin detail"]);

        let failing = FailingUsageHookRunner;
        let error = fetch_plugin_usage(temp.path(), "plugin-usage", Some(&failing))
            .await
            .unwrap_err();
        match error {
            Failure::Fetch(text) => assert_eq!(text, "RuntimeError"),
            Failure::CredentialUnavailable => panic!("expected fetch failure"),
        }
    }
}
