//! Nous Portal account usage snapshot and `x-nous-credits-*` gauge overlay
//! (`agent/account_usage_nous.py`, `agent/credits_tracker.py` usage-window subset).
//!
//! The Portal `/api/oauth/account` payload is normalized into the shared [`UsageSnapshot`]
//! shape: usage-window plans become percent rows from their server-owned `gauges` list (plus
//! top-tier / pause / keep-going lines), classic credit-grant accounts keep their subscription
//! cap gauge and dollar details. Header gauges from the last API response can raise stale
//! portal percentages without ever lowering them.

use std::path::Path;

use serde_json::Value;

use crate::model_picker_usage::PickerUsage;
use crate::usage_gauges::{
    BP_FULL, WindowGauge, all_scope, gauge_title, parse_gauges_at, paused_for_payment,
    top_tier_gauge,
};
use crate::usage_windows::{UsageSnapshot, UsageWindow, epoch_to_iso};

use super::fetch::UsageJsonSource;
use super::warm::UsageWarmRequest;

pub const DEFAULT_NOUS_PORTAL_URL: &str = "https://portal.nousresearch.com";
const DEPLETED_LINE: &str = "Status: access depleted — top up to restore";
const WINDOW_PAUSED_LINE: &str = "Status: included usage paused. Your subscription payment failed. Update your card to restore it. Until then, Hermes uses your credits.";
const WINDOW_PAUSED_OTHER_LINE: &str = "Status: included usage paused. See Billing in the Portal. Until then, Hermes uses your credits.";
const WINDOW_TOP_TIER_USED_UP: &str = "Monthly large-model usage is used up.";
const WINDOW_KEEP_GOING_OFF_STATUS: &str =
    "Keep going on credits: off. Nous sessions wait for the reset.";
const WINDOW_KEEP_GOING_OFF_LINE: &str =
    "Keep going on credits: off. Hermes waits for the reset (turn on in /billing topup).";
const WINDOW_KEEP_GOING_ON_LINE: &str =
    "Keep going on credits: on. Uses your credits when included usage runs out.";
const VALID_SPEND_SOURCES: &[&str] = &["included", "payg"];
const VALID_DENOMINATOR_KINDS: &[&str] = &["subscription_cap", "none", "usage_window"];

/// Validated usage-window credit headers (`CreditsState` subset).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreditsState {
    pub version: i64,
    pub remaining_micros: i64,
    pub remaining_usd: String,
    pub subscription_micros: i64,
    pub subscription_usd: String,
    pub subscription_limit_micros: Option<i64>,
    pub subscription_limit_usd: Option<String>,
    pub rollover_micros: i64,
    pub purchased_micros: i64,
    pub purchased_usd: String,
    pub tool_pool_micros: i64,
    pub tool_pool_gated_off: bool,
    pub denominator_kind: String,
    pub paid_access: bool,
    pub disabled_reason: Option<String>,
    pub as_of_ms: i64,
    pub gauges: Vec<WindowGauge>,
    pub spend_source: Option<String>,
    pub paused_reason: Option<String>,
    pub auto_top_up_enabled: bool,
    pub keep_going_on_credits: Option<bool>,
}

impl CreditsState {
    pub fn is_usage_window(&self) -> bool {
        self.denominator_kind == "usage_window" && !all_scope(&self.gauges).is_empty()
    }

    /// Top-up credits will cover Hermes usage once the included allowance is used up.
    pub fn credits_pay(&self) -> bool {
        self.purchased_micros > 0 && self.keep_going_on_credits != Some(false)
    }

    pub fn depleted(&self) -> bool {
        !self.paid_access
    }
}

fn header_map(headers: &[(String, String)]) -> std::collections::BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.clone()))
        .collect()
}

fn parse_exact_int(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if !text
        .strip_prefix('-')
        .unwrap_or(text)
        .chars()
        .all(|ch| ch.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok()
}

fn parse_micros(raw: &str, signed: bool) -> Option<i64> {
    let value = parse_exact_int(raw)?;
    if !signed && value < 0 {
        return None;
    }
    Some(value)
}

fn valid_usd(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix('-').or(Some(raw)) else {
        return false;
    };
    let Some((whole, cents)) = rest.split_once('.') else {
        return false;
    };
    !whole.is_empty()
        && whole.chars().all(|ch| ch.is_ascii_digit())
        && cents.len() == 2
        && cents.chars().all(|ch| ch.is_ascii_digit())
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn header_field<'a>(
    lowered: &'a std::collections::BTreeMap<String, String>,
    field: &str,
) -> Option<&'a str> {
    let name = if field.starts_with("tool_pool_") {
        format!("x-nous-{}", field.replace('_', "-"))
    } else {
        format!("x-nous-credits-{}", field.replace('_', "-"))
    };
    lowered.get(&name).map(String::as_str)
}

/// `parse_credits_headers`: parse `x-nous-credits-*` (and `x-nous-tool-pool-*`) response
/// headers into a validated [`CreditsState`]. `None` (miss) on any contract violation.
pub fn parse_credits_headers(headers: &[(String, String)], now_ms: i64) -> Option<CreditsState> {
    let lowered = header_map(headers);
    if !lowered.contains_key("x-nous-credits-version") {
        return None;
    }
    let version = parse_exact_int(lowered.get("x-nous-credits-version")?)?;
    if version != 1 {
        return None;
    }
    let denominator_kind = lowered
        .get("x-nous-credits-denominator-kind")
        .map(String::as_str)
        .unwrap_or("none")
        .to_owned();
    if !VALID_DENOMINATOR_KINDS.contains(&denominator_kind.as_str()) {
        return None;
    }
    let window_note = denominator_kind == "usage_window";
    let grant_only = [
        "remaining_micros",
        "remaining_usd",
        "subscription_micros",
        "subscription_usd",
        "rollover_micros",
        "as_of_ms",
    ];
    let window_optional = |name: &str| {
        grant_only.contains(&name) || name == "purchased_micros" || name == "purchased_usd"
    };
    let mut state = CreditsState {
        version,
        denominator_kind: denominator_kind.clone(),
        paid_access: true,
        ..CreditsState::default()
    };
    let mut parse_field = |name: &str, kind: &str, default: Option<&str>| -> Option<()> {
        let raw = header_field(&lowered, name);
        if raw.is_none() && window_note && window_optional(name) {
            return Some(());
        }
        let value = match raw {
            Some(value) => Some(value),
            None => default,
        }?;
        match kind {
            "micros" => {
                let parsed = parse_micros(value, false)?;
                match name {
                    "remaining_micros" => state.remaining_micros = parsed,
                    "rollover_micros" => state.rollover_micros = parsed,
                    "purchased_micros" => state.purchased_micros = parsed,
                    "as_of_ms" => state.as_of_ms = parsed,
                    "tool_pool_micros" => state.tool_pool_micros = parsed,
                    _ => return None,
                }
            }
            "signed" => state.subscription_micros = parse_micros(value, true)?,
            "usd" => {
                if !valid_usd(value) {
                    return None;
                }
                match name {
                    "remaining_usd" => state.remaining_usd = value.to_owned(),
                    "subscription_usd" => state.subscription_usd = value.to_owned(),
                    "purchased_usd" => state.purchased_usd = value.to_owned(),
                    _ => return None,
                }
            }
            "bool" => {
                let parsed = parse_bool(value)?;
                match name {
                    "paid_access" => state.paid_access = parsed,
                    "tool_pool_gated_off" => state.tool_pool_gated_off = parsed,
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    };
    for (name, kind, default) in [
        ("remaining_micros", "micros", None),
        ("subscription_micros", "signed", None),
        ("rollover_micros", "micros", None),
        ("purchased_micros", "micros", None),
        ("as_of_ms", "micros", None),
        ("tool_pool_micros", "micros", Some("0")),
        ("remaining_usd", "usd", None),
        ("subscription_usd", "usd", None),
        ("purchased_usd", "usd", None),
        ("paid_access", "bool", Some("true")),
        ("tool_pool_gated_off", "bool", Some("false")),
    ] {
        parse_field(name, kind, default)?;
    }
    let limit_micros = header_field(&lowered, "subscription_limit_micros");
    let limit_usd = header_field(&lowered, "subscription_limit_usd");
    if let (Some(micros), Some(usd)) = (limit_micros, limit_usd) {
        if !valid_usd(usd) {
            return None;
        }
        state.subscription_limit_micros = Some(parse_micros(micros, false)?);
        state.subscription_limit_usd = Some(usd.to_owned());
    }
    if window_note {
        let raw_gauges = Value::String(lowered.get("x-nous-credits-window-gauges").cloned()?);
        let gauges = parse_gauges_at(&raw_gauges, now_ms)?;
        if all_scope(&gauges).is_empty() {
            return None;
        }
        state.gauges = gauges;
        state.spend_source = lowered
            .get("x-nous-credits-spend-source")
            .filter(|source| VALID_SPEND_SOURCES.contains(&source.as_str()))
            .cloned();
        state.paused_reason = lowered
            .get("x-nous-credits-window-paused-reason")
            .map(|reason| reason.trim().to_owned())
            .filter(|reason| !reason.is_empty());
        state.keep_going_on_credits = lowered
            .get("x-nous-credits-keep-going-on-credits")
            .map(|value| value.trim().to_ascii_lowercase())
            .and_then(|value| match value.as_str() {
                "on" => Some(true),
                "off" => Some(false),
                _ => None,
            });
    }
    state.disabled_reason = lowered.get("x-nous-credits-disabled-reason").cloned();
    Some(state)
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    number.is_finite().then_some(number)
}

fn fmt_usd(value: f64) -> String {
    let negative = value.is_sign_negative();
    let fixed = format!("{:.2}", value.abs());
    let (whole, cents) = fixed.split_once('.').unwrap_or((&fixed, "00"));
    let mut grouped = String::new();
    for (index, ch) in whole.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    format!("{}${grouped}.{cents}", if negative { "-" } else { "" })
}

fn reset_day_subtitle(reset_ms: i64) -> String {
    let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(reset_ms);
    match stamp {
        Some(at) => format!(" Resets {}.", at.format("%b %-d")),
        None => String::new(),
    }
}

fn window_top_tier_line(reset_ms: Option<i64>, keep_going_on_credits: Option<bool>) -> String {
    let resets = reset_ms.map(reset_day_subtitle).unwrap_or_default();
    let tail = if keep_going_on_credits == Some(false) {
        " Your other included usage is still available."
    } else {
        " Past this, large models use your credits."
    };
    format!("{WINDOW_TOP_TIER_USED_UP}{resets}{tail}")
}

fn topup_url(payload: &Value) -> String {
    let base = payload
        .get("portal_base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .unwrap_or(DEFAULT_NOUS_PORTAL_URL)
        .trim_end_matches('/');
    let slug = payload
        .get("org_slug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|slug| !slug.is_empty());
    match slug {
        Some(slug) => {
            let encoded: String = slug
                .bytes()
                .map(|byte| {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                        char::from(byte).to_string()
                    } else {
                        format!("%{byte:02X}")
                    }
                })
                .collect();
            format!("{base}/orgs/{encoded}/billing?topup=open")
        }
        None => format!("{base}/billing?topup=open"),
    }
}

fn usage_window_rows(gauges: &[WindowGauge]) -> Vec<UsageWindow> {
    if gauges.is_empty() || all_scope(gauges).is_empty() {
        return Vec::new();
    }
    gauges
        .iter()
        .map(|gauge| UsageWindow {
            label: gauge_title(gauge),
            used_percent: Some((gauge.used_bp as f64 / BP_FULL as f64 * 100.0).clamp(0.0, 100.0)),
            resets_at: gauge
                .resets_at_ms
                .map(|ms| epoch_to_iso(ms as f64 / 1000.0)),
            scope: "account".to_owned(),
            detail: None,
        })
        .collect()
}

/// Build the Nous credits snapshot from a Portal `/api/oauth/account` payload
/// (`build_nous_credits_snapshot`). Fail-open → `None`.
pub fn build_nous_credits_snapshot(payload: &Value, cta: bool, now: f64) -> Option<UsageSnapshot> {
    let object = payload.as_object()?;
    if object.get("logged_in").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let subscription = object.get("subscription").and_then(Value::as_object);
    let access = object
        .get("paid_service_access_info")
        .and_then(Value::as_object);
    let plan = subscription
        .and_then(|sub| sub.get("plan"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned);
    let paid_access = object.get("paid_service_access").and_then(Value::as_bool);
    let usage_window = object.get("usage_window").and_then(Value::as_object);
    let now_ms = (now * 1000.0).round() as i64;

    let mut windows: Vec<UsageWindow> = Vec::new();
    let mut details: Vec<String> = Vec::new();

    if let Some(window) = usage_window {
        let gauges = window
            .get("gauges")
            .and_then(|value| parse_gauges_at(value, now_ms))
            .unwrap_or_default();
        if !all_scope(&gauges).is_empty() {
            windows = usage_window_rows(&gauges);
            let paused_reason = window
                .get("paused_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty());
            let keep_going = window.get("keep_going_on_credits").and_then(Value::as_bool);
            let top = top_tier_gauge(&gauges);
            let top_full = top.is_some_and(WindowGauge::full);
            let mut window_lines: Vec<String> = Vec::new();
            if top_full {
                window_lines.push(window_top_tier_line(
                    top.and_then(|gauge| gauge.resets_at_ms),
                    keep_going,
                ));
            }
            if let Some(reason) = paused_reason {
                window_lines.push(if paused_for_payment(Some(reason)) {
                    WINDOW_PAUSED_LINE.to_owned()
                } else {
                    WINDOW_PAUSED_OTHER_LINE.to_owned()
                });
            } else if keep_going == Some(false) {
                window_lines.push(if cta {
                    WINDOW_KEEP_GOING_OFF_LINE.to_owned()
                } else {
                    WINDOW_KEEP_GOING_OFF_STATUS.to_owned()
                });
            } else if keep_going == Some(true) {
                window_lines.push(WINDOW_KEEP_GOING_ON_LINE.to_owned());
            }
            details.extend(window_lines.iter().cloned());
            if let Some(topup) =
                access.and_then(|access| finite_number(access.get("purchased_credits_remaining")))
            {
                details.push(format!("Top-up credits: {}", fmt_usd(topup)));
            }
            if paid_access == Some(false) && window_lines.is_empty() {
                details.push(DEPLETED_LINE.to_owned());
            }
            if let Some(period_end) = subscription
                .and_then(|sub| sub.get("current_period_end"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                details.push(format!("Renews: {period_end}"));
            }
            if cta {
                details.push("Top up via /billing topup".to_owned());
            }
            let plan_usage =
                PickerUsage::from_portal_payload(payload, now_ms).map(|usage| usage.to_payload());
            return Some(UsageSnapshot {
                provider: "nous".to_owned(),
                source: "portal-account".to_owned(),
                title: "Nous credits".to_owned(),
                plan,
                fetched_at: Some(now),
                windows,
                details,
                unavailable_reason: None,
                identity: None,
                plan_usage,
            });
        }
    }

    // Classic credit-grant account.
    if let Some(sub) = subscription {
        let cap = finite_number(sub.get("monthly_credits"));
        let remaining = finite_number(sub.get("credits_remaining"));
        if let (Some(cap), Some(remaining)) = (cap, remaining)
            && cap > 0.0
            && remaining <= cap
        {
            windows.push(UsageWindow {
                label: "Subscription".to_owned(),
                used_percent: Some(((cap - remaining) / cap * 100.0).clamp(0.0, 100.0)),
                resets_at: None,
                scope: "account".to_owned(),
                detail: Some(format!("{} of {} left", fmt_usd(remaining), fmt_usd(cap))),
            });
        }
    }
    if let Some(access) = access {
        for (field, label) in [
            ("subscription_credits_remaining", "Subscription credits"),
            ("purchased_credits_remaining", "Top-up credits"),
            ("total_usable_credits", "Total usable"),
        ] {
            if let Some(value) = finite_number(access.get(field)) {
                details.push(format!("{label}: {}", fmt_usd(value)));
            }
        }
    }
    if let Some(sub) = subscription {
        if let Some(rollover) =
            finite_number(sub.get("rollover_credits")).filter(|value| *value > 0.0)
        {
            details.push(format!("Rollover: {}", fmt_usd(rollover)));
        }
        if let Some(period_end) = sub
            .get("current_period_end")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            details.push(format!("Renews: {period_end}"));
        }
    }
    if paid_access == Some(false) {
        details.push(DEPLETED_LINE.to_owned());
    }
    if windows.is_empty() && details.is_empty() {
        return None;
    }
    if cta {
        details.push(format!("Top up: {}", topup_url(payload)));
        details.push("(or run /billing topup)".to_owned());
    }
    Some(UsageSnapshot {
        provider: "nous".to_owned(),
        source: "portal-account".to_owned(),
        title: "Nous credits".to_owned(),
        plan,
        fetched_at: Some(now),
        windows,
        details,
        unavailable_reason: None,
        identity: None,
        plan_usage: None,
    })
}

/// True when *snapshot* carries the stacked-bar usage-window layout (`usage_window`).
pub fn snapshot_is_usage_window(snapshot: &UsageSnapshot) -> bool {
    snapshot.provider == "nous"
        && snapshot.source == "portal-account"
        && snapshot.windows.iter().any(|window| {
            matches!(
                window.label.as_str(),
                "Today" | "This week" | "This month" | "Large models (monthly)"
            )
        })
}

/// Raise window percents to the last response headers when those are ahead of the portal
/// (`apply_header_gauge`). A header from before its gauge reset describes the old window: the
/// portal's fresh number stands.
pub fn apply_header_gauge(
    snapshot: Option<UsageSnapshot>,
    credits_state: Option<&CreditsState>,
    now_ms: i64,
) -> Option<UsageSnapshot> {
    let snapshot = snapshot?;
    let state = credits_state?;
    if !snapshot_is_usage_window(&snapshot) || !state.is_usage_window() {
        return Some(snapshot);
    }
    let mapping: Vec<(String, i64, Option<i64>)> = state
        .gauges
        .iter()
        .map(|gauge| (gauge_title(gauge), gauge.used_bp, gauge.resets_at_ms))
        .collect();
    let mut windows = Vec::with_capacity(snapshot.windows.len());
    let mut changed = false;
    for window in &snapshot.windows {
        let entry = mapping.iter().find(|(label, _, _)| *label == window.label);
        let (header, stale) = match entry {
            Some((_, used_bp, resets_at_ms)) => (
                Some((*used_bp as f64 / BP_FULL as f64 * 100.0).clamp(0.0, 100.0)),
                resets_at_ms.is_some_and(|reset| now_ms >= reset),
            ),
            None => (None, false),
        };
        let header = if stale { None } else { header };
        match (window.used_percent, header) {
            (Some(current), Some(header)) if header > current => {
                changed = true;
                let mut updated = window.clone();
                updated.used_percent = Some(header);
                windows.push(updated);
            }
            _ => windows.push(window.clone()),
        }
    }
    if !changed {
        return Some(snapshot);
    }
    let mut details = snapshot.details.clone();
    if let Some(top) = top_tier_gauge(&state.gauges)
        && top.full()
    {
        let title = gauge_title(top);
        let has_line = details
            .iter()
            .any(|line| line.starts_with(WINDOW_TOP_TIER_USED_UP));
        if !has_line
            && !windows
                .iter()
                .filter(|window| window.label == title)
                .collect::<Vec<_>>()
                .is_empty()
            && !details.iter().any(|line| {
                line.starts_with(WINDOW_TOP_TIER_USED_UP)
                    || line == WINDOW_PAUSED_LINE
                    || line == WINDOW_PAUSED_OTHER_LINE
            })
        {
            details.push(window_top_tier_line(
                top.resets_at_ms,
                state.keep_going_on_credits,
            ));
        }
    }
    Some(UsageSnapshot {
        windows,
        details,
        ..snapshot
    })
}

fn portal_base_url(profile_root: &Path, state: Option<&Value>) -> String {
    let env = hermes_config::credentials::ProfileEnv::load(profile_root);
    for name in ["HERMES_PORTAL_BASE_URL", "NOUS_PORTAL_BASE_URL"] {
        if let Some(value) = env
            .resolve(name, |variable| std::env::var(variable).ok())
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
        {
            return value;
        }
    }
    state
        .and_then(|state| state.get("portal_base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| DEFAULT_NOUS_PORTAL_URL.to_owned())
}

fn nous_state(profile_root: &Path) -> Option<Value> {
    crate::oauth::store::load_provider_state(profile_root, "nous")
}

fn nous_portal_token(profile_root: &Path, request: &UsageWarmRequest) -> Option<String> {
    if let Some(key) = request
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Some(key.to_owned());
    }
    if let Some(state) = nous_state(profile_root) {
        let token = state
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
            });
        if token.is_some() {
            return token;
        }
    }
    crate::pool::Pool::load(profile_root, "nous", crate::pool::Strategy::FillFirst)
        .ok()
        .and_then(|pool| {
            pool.entries()
                .iter()
                .filter(|entry| entry.auth_type == crate::pool::AUTH_TYPE_OAUTH)
                .map(|entry| entry.access_token.trim().to_owned())
                .find(|token| !token.is_empty())
        })
}

/// Fetch the Portal account and normalize it into a usage snapshot through the injected JSON
/// source (read-only; never refreshes or mutates the credential).
pub fn fetch_nous_portal_snapshot(
    source: &dyn UsageJsonSource,
    profile_root: &Path,
    request: &UsageWarmRequest,
    now: f64,
) -> Result<Option<UsageSnapshot>, String> {
    let Some(token) = nous_portal_token(profile_root, request) else {
        return Ok(None);
    };
    let state = nous_state(profile_root);
    let base = request
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| portal_base_url(profile_root, state.as_ref()));
    let url = format!("{base}/api/oauth/account");
    let headers = vec![
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    let payload = source.get_json(&url, &headers, 8.0)?;
    if let Some(error) = payload.get("error").and_then(Value::as_str)
        && !error.trim().is_empty()
    {
        return Err(error.trim().to_owned());
    }
    Ok(build_nous_credits_snapshot(&payload, true, now))
}

/// Parse the last API response's header gauges into snapshot form for callers that want the
/// overlay without re-reading the portal.
pub fn header_gauge_snapshot(
    base: Option<UsageSnapshot>,
    headers: &[(String, String)],
    now_ms: i64,
) -> Option<UsageSnapshot> {
    let state = parse_credits_headers(headers, now_ms);
    apply_header_gauge(base, state.as_ref(), now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;
    const NOW_MS: i64 = 1_800_000_000_000;

    fn gauges(day_bp: i64, week_bp: i64, top_bp: i64) -> Value {
        json!([
            {"id": "day", "scope": "all", "label": "Today", "used_bp": day_bp, "resets_at_ms": NOW_MS + 3_600_000},
            {"id": "week", "scope": "all", "label": "This week", "used_bp": week_bp, "resets_at_ms": NOW_MS + 86_400_000},
            {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": top_bp, "resets_at_ms": NOW_MS + 86_400_000}
        ])
    }

    fn window_headers(day_bp: i64, week_bp: i64, top_bp: i64) -> Vec<(String, String)> {
        let values = [
            ("x-nous-credits-version", "1".to_owned()),
            ("x-nous-credits-remaining-micros", "0".to_owned()),
            ("x-nous-credits-remaining-usd", "0.00".to_owned()),
            ("x-nous-credits-subscription-micros", "0".to_owned()),
            ("x-nous-credits-subscription-usd", "0.00".to_owned()),
            ("x-nous-credits-rollover-micros", "0".to_owned()),
            ("x-nous-credits-purchased-micros", "5000000".to_owned()),
            ("x-nous-credits-purchased-usd", "5.00".to_owned()),
            ("x-nous-credits-as-of-ms", NOW_MS.to_string()),
            ("x-nous-credits-paid-access", "true".to_owned()),
            ("x-nous-credits-denominator-kind", "usage_window".to_owned()),
            (
                "x-nous-credits-window-gauges",
                gauges(day_bp, week_bp, top_bp).to_string(),
            ),
            ("x-nous-credits-spend-source", "included".to_owned()),
        ];
        values
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    #[test]
    fn portal_usage_window_snapshot_renders_rows_and_lines() {
        let payload = json!({
            "logged_in": true,
            "portal_base_url": "https://portal.test",
            "subscription": {"plan": "Pro", "current_period_end": "2026-02-01"},
            "paid_service_access": true,
            "paid_service_access_info": {"purchased_credits_remaining": 5.0},
            "usage_window": {
                "gauges": gauges(7600, 4000, 10000),
                "keep_going_on_credits": false
            }
        });
        let snapshot = build_nous_credits_snapshot(&payload, true, NOW).unwrap();
        assert_eq!(snapshot.provider, "nous");
        assert_eq!(snapshot.source, "portal-account");
        assert_eq!(snapshot.title, "Nous credits");
        assert_eq!(snapshot.plan.as_deref(), Some("Pro"));
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.windows[0].label, "Today");
        assert_eq!(snapshot.windows[0].used_percent, Some(76.0));
        assert!(snapshot.windows[0].resets_at.is_some());
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line.starts_with("Monthly large-model usage is used up."))
        );
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line.contains("Your other included usage is still available."))
        );
        assert!(snapshot.details.iter().any(|line| line == "Keep going on credits: off. Hermes waits for the reset (turn on in /billing topup)."));
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line == "Top-up credits: $5.00")
        );
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line == "Top up via /billing topup")
        );
        assert!(snapshot_is_usage_window(&snapshot));
    }

    #[test]
    fn portal_legacy_snapshot_and_degraded_shapes() {
        let payload = json!({
            "logged_in": true,
            "portal_base_url": "https://portal.test",
            "org_slug": "acme org",
            "subscription": {
                "plan": "Plus",
                "monthly_credits": 20.0,
                "credits_remaining": 5.0,
                "rollover_credits": 2.5,
                "current_period_end": "2026-02-01"
            },
            "paid_service_access": true,
            "paid_service_access_info": {
                "subscription_credits_remaining": 5.0,
                "purchased_credits_remaining": 12.34,
                "total_usable_credits": 17.34
            }
        });
        let snapshot = build_nous_credits_snapshot(&payload, true, NOW).unwrap();
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].label, "Subscription");
        assert_eq!(snapshot.windows[0].used_percent, Some(75.0));
        assert_eq!(
            snapshot.windows[0].detail.as_deref(),
            Some("$5.00 of $20.00 left")
        );
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line == "Rollover: $2.50")
        );
        assert!(
            snapshot.details.iter().any(
                |line| line == "Top up: https://portal.test/orgs/acme%20org/billing?topup=open"
            )
        );
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line == "(or run /billing topup)")
        );

        let depleted = json!({
            "logged_in": true,
            "paid_service_access": false,
            "paid_service_access_info": {"total_usable_credits": 0.0}
        });
        let snapshot = build_nous_credits_snapshot(&depleted, false, NOW).unwrap();
        assert!(snapshot.details.iter().any(|line| line == DEPLETED_LINE));
        assert!(build_nous_credits_snapshot(&json!({"logged_in": false}), true, NOW).is_none());
        assert!(build_nous_credits_snapshot(&json!({}), true, NOW).is_none());
    }

    #[test]
    fn credits_header_parser_validates_contract_and_applies_overlay() {
        let headers = window_headers(7600, 4000, 0);
        let state = parse_credits_headers(&headers, NOW_MS).unwrap();
        assert!(state.is_usage_window());
        assert_eq!(state.gauges.len(), 3);
        assert_eq!(state.spend_source.as_deref(), Some("included"));
        assert!(state.credits_pay());

        let mut bad = headers.clone();
        bad.push(("x-nous-credits-version".into(), "2".into()));
        assert!(parse_credits_headers(&bad, NOW_MS).is_none());
        let mut bad = headers.clone();
        bad.retain(|(name, _)| name != "x-nous-credits-window-gauges");
        assert!(parse_credits_headers(&bad, NOW_MS).is_none());
        let mut bad = headers.clone();
        bad.push(("x-nous-credits-rollover-micros".into(), "-1".into()));
        assert!(parse_credits_headers(&bad, NOW_MS).is_none());

        let mut snapshot = build_nous_credits_snapshot(
            &json!({
                "logged_in": true,
                "usage_window": {"gauges": gauges(5000, 4000, 0)}
            }),
            true,
            NOW,
        )
        .unwrap();
        let header_state =
            parse_credits_headers(&window_headers(8000, 4000, 10000), NOW_MS).unwrap();
        snapshot = apply_header_gauge(Some(snapshot), Some(&header_state), NOW_MS).unwrap();
        assert_eq!(snapshot.windows[0].used_percent, Some(80.0));
        assert!(
            snapshot
                .details
                .iter()
                .any(|line| line.starts_with(WINDOW_TOP_TIER_USED_UP))
        );
    }

    #[test]
    fn header_parser_allows_window_notes_without_grant_fields() {
        let mut headers: Vec<(String, String)> = window_headers(100, 200, 0)
            .into_iter()
            .filter(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "x-nous-credits-remaining-micros"
                        | "x-nous-credits-remaining-usd"
                        | "x-nous-credits-subscription-micros"
                        | "x-nous-credits-subscription-usd"
                        | "x-nous-credits-rollover-micros"
                        | "x-nous-credits-as-of-ms"
                )
            })
            .collect();
        let state = parse_credits_headers(&headers, NOW_MS).unwrap();
        assert!(state.is_usage_window());
        assert!(state.paid_access);
        headers.push(("x-nous-credits-keep-going-on-credits".into(), "OFF".into()));
        let state = parse_credits_headers(&headers, NOW_MS).unwrap();
        assert_eq!(state.keep_going_on_credits, Some(false));
        assert!(!state.credits_pay());
        let mut paused = headers;
        paused.push((
            "x-nous-credits-window-paused-reason".into(),
            "payment_past_due".into(),
        ));
        let state = parse_credits_headers(&paused, NOW_MS).unwrap();
        assert_eq!(state.paused_reason.as_deref(), Some("payment_past_due"));
    }
}
