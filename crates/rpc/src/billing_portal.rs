//! Profile-backed billing/usage/subscription RPC backend (`agent/billing_view.py`,
//! `agent/subscription_view.py`, `tui_gateway/billing_view.py`).
//!
//! Read routes fetch the Portal's `/api/billing/state` or `/api/billing/subscription` payload
//! through the injectable [`BillingPortal`] seam and attach the normalized Portal account
//! snapshot's usage model and plan-usage chrome. Fail-open: a logged-out profile or Portal HTTP
//! failure keeps the existing logged-out envelopes. Money stays decimal strings end to end;
//! formatting only happens for display fields.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hermes_providers::billing_usage::{
    UsageModel, format_renews, usage_model_from_account, usage_model_json,
};
use hermes_providers::model_picker_usage::nous_picker_usage_with;
use hermes_providers::nous_account::{
    DEFAULT_NOUS_PORTAL_URL, DefaultPortalAccountSeams, NousAccountInfoSource,
    PortalAccountOptions, PortalAccountSeams, cached_nous_portal_account_info_at,
    get_nous_portal_account_info_with, held_connectors_token, now_epoch,
};
use hermes_providers::oauth::store;
use hermes_providers::pool::{AUTH_TYPE_OAUTH, Pool, Strategy};
use serde_json::{Map, Value, json};

use crate::billing::BillingBackend;

/// Logger-free Portal billing error carrying the wire contract fields (used by action
/// envelopes and the fail-open state builders).
#[derive(Clone, Debug)]
pub struct PortalBillingError {
    pub message: String,
    pub error: Option<String>,
    pub status: Option<u16>,
    pub portal_url: Option<String>,
    pub retry_after: Option<i64>,
    pub payload: Value,
    pub actor: Option<String>,
    pub code: Option<String>,
    pub recovery: Option<String>,
    pub auth: bool,
}

impl PortalBillingError {
    pub fn auth(message: impl Into<String>) -> Box<Self> {
        Box::new(Self {
            message: message.into(),
            error: Some("invalid_token".to_owned()),
            status: Some(401),
            portal_url: None,
            retry_after: None,
            payload: json!({}),
            actor: None,
            code: None,
            recovery: None,
            auth: true,
        })
    }

    pub fn failure(message: impl Into<String>) -> Box<Self> {
        Box::new(Self {
            message: message.into(),
            error: None,
            status: None,
            portal_url: None,
            retry_after: None,
            payload: json!({}),
            actor: None,
            code: None,
            recovery: None,
            auth: false,
        })
    }
}

/// Injectable Portal billing HTTP seam (`GET /api/billing/state`, `/api/billing/subscription`).
pub trait BillingPortal: Send + Sync {
    fn get_json(
        &self,
        profile_root: &Path,
        endpoint: &str,
        timeout_seconds: f64,
    ) -> Result<Value, Box<PortalBillingError>>;
}

/// Default bounded blocking Portal billing client. Resolves the bearer token and Portal base
/// from the profile auth store / environment, never refreshes tokens.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpBillingPortal;

fn portal_base_from_profile(profile_root: &Path) -> String {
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
    store::load_provider_state(profile_root, "nous")
        .and_then(|state| {
            state
                .get("portal_base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(|url| url.trim_end_matches('/').to_owned())
        })
        .unwrap_or_else(|| DEFAULT_NOUS_PORTAL_URL.to_owned())
}

fn portal_token(profile_root: &Path) -> Option<String> {
    if let Some(state) = store::load_provider_state(profile_root, "nous")
        && let Some(token) = held_connectors_token(&state, None, now_epoch())
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
    {
        return Some(token);
    }
    Pool::load(profile_root, "nous", Strategy::FillFirst)
        .ok()
        .and_then(|pool| {
            pool.entries()
                .iter()
                .filter(|entry| entry.auth_type.trim().eq_ignore_ascii_case(AUTH_TYPE_OAUTH))
                .map(|entry| entry.runtime_key().trim().to_owned())
                .find(|token| !token.is_empty())
        })
}

fn absolutize_portal_url(base: &str, raw: Option<&Value>) -> Option<String> {
    let raw = raw?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Some(raw.to_owned());
    }
    Some(format!(
        "{}/{}",
        base.trim().trim_end_matches('/'),
        raw.trim_start_matches('/')
    ))
}

fn billing_error_from_response(
    status: u16,
    payload: Value,
    retry_after: Option<i64>,
    base: &str,
) -> Box<PortalBillingError> {
    let object = payload.as_object();
    let server_error = object
        .and_then(|object| object.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let server_message = object
        .and_then(|object| object.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let fallback = match (status, server_error.as_deref()) {
        (401, Some("session_revoked")) => "Your session was logged out — log in again.",
        (403, Some("remote_spending_revoked")) => "Remote spending was stopped for this terminal.",
        (403, Some("insufficient_scope")) => "This action needs the billing:manage scope.",
        (_, Some("stripe_unavailable")) => "Stripe is temporarily unavailable — try again shortly.",
        (_, Some("upgrade_cap_exceeded")) => {
            "Daily plan-change limit reached — try again tomorrow."
        }
        (401, _) => "Authentication required.",
        (403, _) => "Billing request denied.",
        (429 | 503, _) => "Rate limited — try again shortly.",
        _ => "",
    };
    let message = server_message
        .or_else(|| server_error.clone())
        .unwrap_or_else(|| {
            if fallback.is_empty() {
                format!("Billing request failed ({status}).")
            } else {
                fallback.to_owned()
            }
        });
    let portal_url = absolutize_portal_url(base, object.and_then(|object| object.get("portalUrl")));
    let actor = object
        .and_then(|object| object.get("actor"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let code = object
        .and_then(|object| object.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let recovery = object
        .and_then(|object| object.get("recovery"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let payload = if object.is_some() { payload } else { json!({}) };
    Box::new(PortalBillingError {
        message,
        error: server_error,
        status: Some(status),
        portal_url,
        retry_after,
        payload,
        actor,
        code,
        recovery,
        auth: status == 401,
    })
}

impl BillingPortal for HttpBillingPortal {
    fn get_json(
        &self,
        profile_root: &Path,
        endpoint: &str,
        timeout_seconds: f64,
    ) -> Result<Value, Box<PortalBillingError>> {
        let token = portal_token(profile_root).ok_or_else(|| {
            PortalBillingError::auth("Not logged into Nous Portal — run `hermes portal` to log in.")
        })?;
        let base = portal_base_from_profile(profile_root);
        let url = format!("{}{}", base.trim_end_matches('/'), endpoint);
        let timeout = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
            timeout_seconds
        } else {
            15.0
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(timeout))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                PortalBillingError::failure(format!("Could not reach Nous Portal: {error}"))
            })?;
        let response = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .bearer_auth(token)
            .send()
            .map_err(|error| {
                let message = if error.is_timeout() {
                    "Could not reach Nous Portal: timed out"
                } else if error.is_connect() {
                    "Could not reach Nous Portal: connection failed"
                } else {
                    "Could not reach Nous Portal"
                };
                PortalBillingError::failure(message)
            })?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok());
        let text = response.text().unwrap_or_default();
        if !status.is_success() {
            let payload: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
            return Err(billing_error_from_response(
                status.as_u16(),
                payload,
                retry_after,
                &base,
            ));
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str::<Value>(&text).map_err(|_| {
            Box::new(PortalBillingError {
                message: "Billing endpoint returned a non-JSON response (it may not be available on this deployment).".to_owned(),
                error: Some("endpoint_unavailable".to_owned()),
                status: Some(status.as_u16()),
                portal_url: None,
                retry_after: None,
                payload: json!({}),
                actor: None,
                code: None,
                recovery: None,
                auth: false,
            })
        })
    }
}

// ── Decimal money helpers ────────────────────────────────────────────────────

fn parse_money(value: Option<&Value>) -> Option<String> {
    let raw = match value? {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let (sign, body) = match raw.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", raw.strip_prefix('+').unwrap_or(&raw)),
    };
    if body.is_empty() {
        return None;
    }
    let (whole, frac) = match body.split_once('.') {
        Some((whole, frac)) => (whole, Some(frac)),
        None => (body, None),
    };
    if whole.is_empty() && frac.is_none_or(str::is_empty) {
        return None;
    }
    if !whole.chars().all(|ch| ch.is_ascii_digit())
        || frac.is_some_and(|frac| !frac.chars().all(|ch| ch.is_ascii_digit()))
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let mut out = String::from(sign);
    out.push_str(whole);
    if let Some(frac) = frac
        && !frac.is_empty()
    {
        out.push('.');
        out.push_str(frac);
    }
    Some(out)
}

fn money_negative(value: &str) -> bool {
    value.starts_with('-')
}

fn money_unsigned(value: &str) -> &str {
    value.strip_prefix(['-', '+']).unwrap_or(value)
}

fn money_is_zero(value: &str) -> bool {
    money_unsigned(value)
        .chars()
        .all(|ch| ch == '0' || ch == '.')
}

fn money_is_positive(value: &str) -> bool {
    !money_negative(value) && !money_is_zero(value)
}

fn group_digits(digits: &str) -> String {
    let mut out = String::new();
    for (index, ch) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn increment_decimal_digits(whole: &str, frac2: &str) -> (String, String) {
    let mut frac: i64 = frac2.parse().unwrap_or(0);
    let mut whole_digits: Vec<u8> = whole.bytes().map(|byte| byte - b'0').collect();
    frac += 1;
    if frac >= 100 {
        frac -= 100;
        let mut index = whole_digits.len();
        let mut carry = 1;
        while index > 0 && carry > 0 {
            index -= 1;
            let sum = whole_digits[index] + carry;
            whole_digits[index] = sum % 10;
            carry = sum / 10;
        }
        if carry > 0 {
            whole_digits.insert(0, carry);
        }
    }
    let whole: String = whole_digits
        .into_iter()
        .map(|digit| char::from(b'0' + digit))
        .collect();
    (whole, format!("{frac:02}"))
}

fn quantize_two(whole: &str, frac: &str) -> (String, String) {
    let mut digits: Vec<u8> = frac.bytes().map(|byte| byte - b'0').collect();
    while digits.len() < 3 {
        digits.push(0);
    }
    let kept = format!("{}{}", digits[0], digits[1]);
    let dropped = digits[2];
    let rest_nonzero = digits[3..].iter().any(|digit| *digit != 0);
    let second_odd = digits[1] % 2 == 1;
    let round_up = dropped > 5 || (dropped == 5 && (rest_nonzero || second_odd));
    if round_up {
        increment_decimal_digits(whole, &kept)
    } else {
        (whole.to_owned(), kept)
    }
}

/// `$X` for whole dollars, `$X.YY` (exactly 2dp) otherwise; `None` -> `—`.
pub fn format_money(value: Option<&str>, grouped: bool) -> String {
    let Some(value) = value else {
        return "—".to_owned();
    };
    let negative = money_negative(value);
    let unsigned = money_unsigned(value);
    let (whole, frac) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let integral = frac.chars().all(|ch| ch == '0');
    if integral {
        let whole = if grouped {
            group_digits(whole)
        } else {
            whole.to_owned()
        };
        format!("${}{whole}", if negative { "-" } else { "" })
    } else {
        let (whole, frac) = quantize_two(whole, frac);
        let whole = if grouped { group_digits(&whole) } else { whole };
        format!("${}{whole}.{frac}", if negative { "-" } else { "" })
    }
}

fn text_field(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn parse_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

// ── Billing state parser/serializer ──────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardInfo {
    pub brand: String,
    pub last4: String,
    pub resolved_via: Option<String>,
}

impl CardInfo {
    pub fn masked(&self) -> String {
        if self.last4.is_empty() {
            self.brand.clone()
        } else {
            format!("{} ····{}", self.brand, self.last4)
        }
    }

    pub fn provenance(&self) -> Option<&'static str> {
        match self.resolved_via.as_deref()? {
            "subPin" => Some("the card on your subscription"),
            "customerDefault" => Some("your default card saved on the portal"),
            "autoRefill" => Some("your auto-reload card"),
            _ => None,
        }
    }

    pub fn display(&self) -> String {
        match self.provenance() {
            Some(label) => format!("{} — {label}", self.masked()),
            None => self.masked(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaymentMethodInfo {
    pub kind: String,
    pub brand: Option<String>,
    pub last4: Option<String>,
    pub wallet: Option<String>,
    pub email: Option<String>,
    pub resolved_via: Option<String>,
    pub raw_kind: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonthlyCap {
    pub limit_usd: Option<String>,
    pub spent_this_month_usd: Option<String>,
    pub is_default_ceiling: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoReloadCard {
    pub kind: String,
    pub payment_method_id: Option<String>,
    pub brand: Option<String>,
    pub last4: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoReload {
    pub enabled: bool,
    pub threshold_usd: Option<String>,
    pub reload_to_usd: Option<String>,
    pub card: Option<AutoReloadCard>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillingState {
    pub logged_in: bool,
    pub org_id: Option<String>,
    pub org_slug: Option<String>,
    pub org_name: Option<String>,
    pub role: Option<String>,
    pub can_change_plan_raw: Option<bool>,
    pub balance_usd: Option<String>,
    pub cli_billing_enabled: bool,
    pub charge_presets: Vec<String>,
    pub min_usd: Option<String>,
    pub max_usd: Option<String>,
    pub card: Option<CardInfo>,
    pub payment_method: Option<PaymentMethodInfo>,
    pub monthly_cap: Option<MonthlyCap>,
    pub auto_reload: Option<AutoReload>,
    pub keep_going_on_credits: Option<bool>,
    pub portal_url: Option<String>,
    pub error: Option<String>,
}

impl BillingState {
    pub fn is_admin(&self) -> bool {
        self.role.as_deref().is_some_and(|role| {
            matches!(role.trim().to_ascii_uppercase().as_str(), "OWNER" | "ADMIN")
        })
    }

    pub fn can_change_plan(&self) -> bool {
        self.can_change_plan_raw.unwrap_or_else(|| self.is_admin())
    }

    pub fn can_charge(&self) -> bool {
        self.can_change_plan() && self.cli_billing_enabled
    }
}

fn parse_card(value: Option<&Value>) -> Option<CardInfo> {
    let object = value?.as_object()?;
    let brand = object.get("brand")?.as_str()?.to_owned();
    let last4 = object.get("last4")?.as_str()?.to_owned();
    Some(CardInfo {
        brand,
        last4,
        resolved_via: text_field(object.get("resolvedVia")),
    })
}

fn parse_payment_method(value: Option<&Value>) -> Option<PaymentMethodInfo> {
    let object = value?.as_object()?;
    let kind = object.get("kind")?.as_str()?.to_owned();
    let resolved_via = text_field(object.get("resolvedVia"));
    let brand = text_field(object.get("brand"));
    let last4 = text_field(object.get("last4"));
    if kind == "card" && brand.is_some() && last4.is_some() {
        return Some(PaymentMethodInfo {
            kind,
            brand,
            last4,
            wallet: text_field(object.get("wallet")),
            email: None,
            resolved_via,
            raw_kind: None,
        });
    }
    if kind == "link" {
        return Some(PaymentMethodInfo {
            kind,
            brand: None,
            last4: None,
            wallet: None,
            email: text_field(object.get("email")),
            resolved_via,
            raw_kind: None,
        });
    }
    Some(PaymentMethodInfo {
        kind: "unknown".to_owned(),
        raw_kind: Some(kind),
        resolved_via,
        ..PaymentMethodInfo::default()
    })
}

fn parse_monthly_cap(value: Option<&Value>) -> Option<MonthlyCap> {
    let object = value?.as_object()?;
    Some(MonthlyCap {
        limit_usd: parse_money(object.get("limitUsd")),
        spent_this_month_usd: parse_money(object.get("spentThisMonthUsd")),
        is_default_ceiling: truthy(object.get("isDefaultCeiling")),
    })
}

fn parse_auto_reload_card(value: Option<&Value>) -> Option<AutoReloadCard> {
    let object = value?.as_object()?;
    let kind = object.get("kind")?.as_str()?;
    if !matches!(kind, "canonical" | "distinct" | "none") {
        return None;
    }
    if kind != "distinct" {
        return Some(AutoReloadCard {
            kind: kind.to_owned(),
            ..AutoReloadCard::default()
        });
    }
    Some(AutoReloadCard {
        kind: kind.to_owned(),
        payment_method_id: text_field(object.get("paymentMethodId")),
        brand: text_field(object.get("brand")),
        last4: text_field(object.get("last4")),
    })
}

fn parse_auto_reload(value: Option<&Value>) -> Option<AutoReload> {
    let object = value?.as_object()?;
    Some(AutoReload {
        enabled: truthy(object.get("enabled")),
        threshold_usd: parse_money(object.get("thresholdUsd")),
        reload_to_usd: parse_money(object.get("reloadToUsd")),
        card: parse_auto_reload_card(object.get("card")),
    })
}

fn parse_keep_going(value: Option<&Value>) -> Option<bool> {
    value
        .and_then(Value::as_object)
        .and_then(|object| object.get("enabled"))
        .and_then(Value::as_bool)
}

fn org_fields(payload: &Value) -> (Option<Map<String, Value>>, Option<bool>) {
    let org = payload
        .get("org")
        .and_then(Value::as_object)
        .filter(|object| !object.is_empty())
        .cloned();
    let can_change = payload.get("canChangePlan").and_then(Value::as_bool);
    (org, can_change)
}

/// Map a raw `/api/billing/state` JSON dict into [`BillingState`].
pub fn billing_state_from_payload(payload: &Value, portal_url: Option<String>) -> BillingState {
    let (org, can_change_plan_raw) = org_fields(payload);
    let bounds = payload.get("bounds").and_then(Value::as_object);
    let presets = payload
        .get("chargePresets")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_money(Some(item)))
                .collect()
        })
        .unwrap_or_default();
    let card = payload.get("card");
    let org_field = |key: &str| {
        org.as_ref()
            .and_then(|object| object.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    BillingState {
        logged_in: true,
        org_id: org_field("id"),
        org_slug: org_field("slug"),
        org_name: org_field("name"),
        role: org_field("role"),
        can_change_plan_raw,
        balance_usd: parse_money(payload.get("balanceUsd")),
        cli_billing_enabled: truthy(payload.get("cliBillingEnabled")),
        charge_presets: presets,
        min_usd: bounds.and_then(|bounds| parse_money(bounds.get("minUsd"))),
        max_usd: bounds.and_then(|bounds| parse_money(bounds.get("maxUsd"))),
        card: parse_card(card),
        payment_method: parse_payment_method(payload.get("paymentMethod")),
        monthly_cap: parse_monthly_cap(payload.get("monthlyCap")),
        auto_reload: parse_auto_reload(payload.get("autoReload")),
        keep_going_on_credits: parse_keep_going(payload.get("keepGoingOnCredits")),
        portal_url,
        error: None,
    }
}

fn card_json(card: &CardInfo) -> Value {
    json!({
        "brand": card.brand,
        "last4": card.last4,
        "masked": card.masked(),
        "display": card.display(),
        "resolved_via": card.resolved_via,
    })
}

fn payment_method_json(pm: &PaymentMethodInfo) -> Value {
    match pm.kind.as_str() {
        "card" => json!({
            "kind": "card",
            "brand": pm.brand,
            "last4": pm.last4,
            "wallet": pm.wallet,
            "resolved_via": pm.resolved_via,
        }),
        "link" => json!({
            "kind": "link",
            "email": pm.email,
            "resolved_via": pm.resolved_via,
        }),
        _ => json!({
            "kind": "unknown",
            "raw_kind": pm.raw_kind,
            "resolved_via": pm.resolved_via,
        }),
    }
}

fn monthly_cap_json(cap: &MonthlyCap) -> Value {
    json!({
        "limit_usd": cap.limit_usd,
        "limit_display": format_money(cap.limit_usd.as_deref(), false),
        "spent_this_month_usd": cap.spent_this_month_usd,
        "spent_display": format_money(cap.spent_this_month_usd.as_deref(), false),
        "is_default_ceiling": cap.is_default_ceiling,
    })
}

fn auto_reload_card_json(card: &AutoReloadCard) -> Value {
    if card.kind == "distinct" {
        json!({
            "kind": card.kind,
            "payment_method_id": card.payment_method_id,
            "brand": card.brand,
            "last4": card.last4,
        })
    } else {
        json!({"kind": card.kind})
    }
}

fn auto_reload_json(reload: &AutoReload) -> Value {
    json!({
        "enabled": reload.enabled,
        "threshold_usd": reload.threshold_usd,
        "threshold_display": format_money(reload.threshold_usd.as_deref(), false),
        "reload_to_usd": reload.reload_to_usd,
        "reload_to_display": format_money(reload.reload_to_usd.as_deref(), false),
        "card": reload.card.as_ref().map(auto_reload_card_json),
    })
}

fn serialize_billing_state(state: &BillingState, usage: Value, plan_usage: Value) -> Value {
    if !state.logged_in {
        let mut out = crate::billing::logged_out_state();
        if let Some(error) = &state.error
            && let Some(object) = out.as_object_mut()
        {
            object.insert("error".to_owned(), json!(error));
        }
        if let Some(portal_url) = &state.portal_url
            && let Some(object) = out.as_object_mut()
        {
            object.insert("portal_url".to_owned(), json!(portal_url));
        }
        return out;
    }
    json!({
        "ok": true,
        "logged_in": true,
        "free_tier_account": false,
        "free_tier_model": null,
        "org_name": state.org_name,
        "org_slug": state.org_slug,
        "role": state.role,
        "is_admin": state.is_admin(),
        "can_change_plan": state.can_change_plan(),
        "can_charge": state.can_charge(),
        "balance_usd": state.balance_usd,
        "balance_display": format_money(state.balance_usd.as_deref(), false),
        "cli_billing_enabled": state.cli_billing_enabled,
        "charge_presets": state.charge_presets,
        "charge_presets_display": state.charge_presets.iter().map(|preset| format_money(Some(preset), false)).collect::<Vec<_>>(),
        "min_usd": state.min_usd,
        "max_usd": state.max_usd,
        "card": state.card.as_ref().map(card_json),
        "payment_method": state.payment_method.as_ref().map(payment_method_json),
        "monthly_cap": state.monthly_cap.as_ref().map(monthly_cap_json),
        "auto_reload": state.auto_reload.as_ref().map(auto_reload_json),
        "keep_going_on_credits": state.keep_going_on_credits,
        "portal_url": state.portal_url,
        "error": state.error,
        "usage": usage,
        "plan_usage": plan_usage,
    })
}

// ── Subscription state parser/serializer ─────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CurrentSubscription {
    pub tier_id: Option<String>,
    pub tier_name: Option<String>,
    pub monthly_credits: Option<String>,
    pub credits_remaining: Option<String>,
    pub cycle_ends_at: Option<String>,
    pub pending_downgrade_tier_name: Option<String>,
    pub pending_downgrade_at: Option<String>,
    pub cancel_at_period_end: bool,
    pub cancellation_effective_at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscriptionTier {
    pub tier_id: String,
    pub name: String,
    pub tier_order: i64,
    pub dollars_per_month: Option<String>,
    pub monthly_credits: Option<String>,
    pub is_current: bool,
    pub is_enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscriptionState {
    pub logged_in: bool,
    pub org_name: Option<String>,
    pub org_id: Option<String>,
    pub role: Option<String>,
    pub can_change_plan_raw: Option<bool>,
    pub context: String,
    pub current: Option<CurrentSubscription>,
    pub tiers: Vec<SubscriptionTier>,
    pub portal_url: Option<String>,
    pub error: Option<String>,
    pub no_subscription: bool,
}

impl SubscriptionState {
    pub fn is_admin(&self) -> bool {
        self.role.as_deref().is_some_and(|role| {
            matches!(role.trim().to_ascii_uppercase().as_str(), "OWNER" | "ADMIN")
        })
    }

    pub fn can_change_plan(&self) -> bool {
        self.can_change_plan_raw.unwrap_or_else(|| self.is_admin())
    }

    /// True for a paid subscription, False for Free, None when the plan cannot be identified.
    pub fn paid_plan(&self) -> Option<bool> {
        if !self.logged_in {
            return None;
        }
        let tier = self.tiers.iter().find(|tier| match &self.current {
            Some(current) => current.tier_id.as_deref() == Some(tier.tier_id.as_str()),
            None => tier.is_current,
        });
        if let Some(tier) = tier {
            if tier.tier_order > 0
                || tier
                    .dollars_per_month
                    .as_deref()
                    .is_some_and(money_is_positive)
            {
                return Some(true);
            }
            if tier.name.trim().eq_ignore_ascii_case("free")
                && tier.dollars_per_month.as_deref().is_some_and(money_is_zero)
            {
                return Some(false);
            }
        } else if self.no_subscription
            || self.current.as_ref().is_some_and(|current| {
                current
                    .tier_name
                    .as_deref()
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case("free"))
            })
        {
            return Some(false);
        }
        None
    }
}

fn tier_id(raw: Option<&Value>) -> Option<String> {
    let object = raw?.as_object()?;
    text_field(object.get("tierId")).or_else(|| text_field(object.get("id")))
}

fn parse_current(raw: Option<&Value>) -> Option<CurrentSubscription> {
    let object = raw?.as_object()?;
    let tier_id = tier_id(raw)?;
    Some(CurrentSubscription {
        tier_id: Some(tier_id),
        tier_name: text_field(object.get("tierName")).or_else(|| text_field(object.get("name"))),
        monthly_credits: parse_money(object.get("monthlyCredits")),
        credits_remaining: parse_money(object.get("creditsRemaining")),
        cycle_ends_at: text_field(object.get("cycleEndsAt")),
        pending_downgrade_tier_name: text_field(object.get("pendingDowngradeTierName")),
        pending_downgrade_at: text_field(object.get("pendingDowngradeAt")),
        cancel_at_period_end: truthy(object.get("cancelAtPeriodEnd")),
        cancellation_effective_at: text_field(object.get("cancellationEffectiveAt")),
    })
}

fn parse_tier(raw: &Value) -> Option<SubscriptionTier> {
    let object = raw.as_object()?;
    let tier_id = tier_id(Some(raw))?;
    let order = parse_int(object.get("tierOrder")).unwrap_or(0);
    let is_enabled = match object.get("isEnabled") {
        None | Some(Value::Null) => true,
        Some(value) => truthy(Some(value)),
    };
    Some(SubscriptionTier {
        tier_id,
        name: text_field(object.get("name")).unwrap_or_default(),
        tier_order: order,
        dollars_per_month: parse_money(object.get("dollarsPerMonthDisplay")),
        monthly_credits: parse_money(object.get("monthlyCredits")),
        is_current: truthy(object.get("isCurrent")),
        is_enabled,
    })
}

/// Map a raw `/api/billing/subscription` JSON dict into [`SubscriptionState`].
pub fn subscription_state_from_payload(
    payload: &Value,
    portal_url: Option<String>,
) -> SubscriptionState {
    let (org, can_change_plan_raw) = org_fields(payload);
    let context = match payload.get("context").and_then(Value::as_str) {
        Some("team") => "team",
        _ => "personal",
    }
    .to_owned();
    let tiers = payload
        .get("tiers")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_tier).collect())
        .unwrap_or_default();
    let org_field = |key: &str| {
        org.as_ref()
            .and_then(|object| object.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    SubscriptionState {
        logged_in: true,
        org_name: org_field("name"),
        org_id: org_field("id"),
        role: org_field("role"),
        can_change_plan_raw,
        context,
        current: parse_current(payload.get("current")),
        no_subscription: payload.get("current").is_some_and(Value::is_null),
        tiers,
        portal_url,
        error: None,
    }
}

fn serialize_subscription_state(
    state: &SubscriptionState,
    usage: Value,
    plan_usage: Value,
) -> Value {
    if !state.logged_in {
        return json!({
            "ok": true,
            "logged_in": false,
            "error": "could not load subscription state",
        });
    }
    let current = state.current.as_ref().map(|current| {
        json!({
            "tier_id": current.tier_id,
            "tier_name": current.tier_name,
            "monthly_credits": current.monthly_credits,
            "credits_remaining": current.credits_remaining,
            "cycle_ends_at": current.cycle_ends_at,
            "pending_downgrade_tier_name": current.pending_downgrade_tier_name,
            "pending_downgrade_at": current.pending_downgrade_at,
            "pending_downgrade_display": format_renews(current.pending_downgrade_at.as_deref()),
            "cancel_at_period_end": current.cancel_at_period_end,
            "cancellation_effective_at": current.cancellation_effective_at,
            "cancellation_effective_display": format_renews(current.cancellation_effective_at.as_deref()),
        })
    });
    let tiers: Vec<Value> = state
        .tiers
        .iter()
        .map(|tier| {
            json!({
                "tier_id": tier.tier_id,
                "name": tier.name,
                "tier_order": tier.tier_order,
                "dollars_per_month_display": format_money(tier.dollars_per_month.as_deref(), true),
                "monthly_credits": tier.monthly_credits,
                "is_current": tier.is_current,
                "is_enabled": tier.is_enabled,
            })
        })
        .collect();
    json!({
        "ok": true,
        "logged_in": true,
        "is_admin": state.is_admin(),
        "can_change_plan": state.can_change_plan(),
        "org_name": state.org_name,
        "org_id": state.org_id,
        "paid_plan": state.paid_plan(),
        "role": state.role,
        "context": state.context,
        "current": current,
        "tiers": tiers,
        "portal_url": state.portal_url,
        "error": state.error,
        "usage": usage,
        "plan_usage": plan_usage,
    })
}

// ── Profile-backed backend ───────────────────────────────────────────────────

/// Default billing backend wired to the Portal HTTP client and the normalized Portal account
/// snapshot cache. Every external edge is injectable for deterministic tests.
pub struct ProfileBillingBackend {
    portal: Arc<dyn BillingPortal>,
    seams: Arc<dyn PortalAccountSeams>,
    account_options: Option<PortalAccountOptions>,
}

impl Default for ProfileBillingBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ProfileBillingBackend {
    pub fn new() -> Self {
        Self {
            portal: Arc::new(HttpBillingPortal),
            seams: Arc::new(DefaultPortalAccountSeams),
            account_options: None,
        }
    }

    pub fn with_portal(mut self, portal: Arc<dyn BillingPortal>) -> Self {
        self.portal = portal;
        self
    }

    pub fn with_account_seams(mut self, seams: Arc<dyn PortalAccountSeams>) -> Self {
        self.seams = seams;
        self
    }

    /// Pin the snapshot clock/options (deterministic tests and embedders).
    pub fn with_account_options(mut self, options: PortalAccountOptions) -> Self {
        self.account_options = Some(options);
        self
    }

    fn options(&self) -> PortalAccountOptions {
        self.account_options.clone().unwrap_or_default()
    }

    fn account_info(
        &self,
        profile_root: &Path,
        force_fresh: bool,
    ) -> hermes_providers::nous_account::NousPortalAccountInfo {
        let mut options = self.options();
        if !force_fresh
            && let Some(info) = cached_nous_portal_account_info_at(
                profile_root,
                self.seams.as_ref(),
                false,
                options.monotonic_now,
            )
            && info.source == NousAccountInfoSource::AccountApi
        {
            return info;
        }
        options.force_fresh = true;
        get_nous_portal_account_info_with(profile_root, self.seams.as_ref(), &options)
    }

    fn usage_model(&self, profile_root: &Path) -> UsageModel {
        let info = self.account_info(profile_root, false);
        if info.source == NousAccountInfoSource::Error || !info.logged_in {
            return UsageModel::default();
        }
        usage_model_from_account(Some(&info))
    }

    fn usage_payload(&self, profile_root: &Path, logged_in: bool) -> Value {
        if !logged_in {
            return json!({"available": false});
        }
        usage_model_json(&self.usage_model(profile_root))
    }

    fn plan_usage_payload(&self, profile_root: &Path, logged_in: bool) -> Value {
        if !logged_in {
            return Value::Null;
        }
        let options = self.options();
        let snapshot = cached_nous_portal_account_info_at(
            profile_root,
            self.seams.as_ref(),
            true,
            options.monotonic_now,
        );
        let on_window = snapshot
            .as_ref()
            .and_then(|info| info.usage_window.as_ref())
            .is_some_and(|window| window.is_complete_window());
        if !on_window {
            return Value::Null;
        }
        let now_ms = (options.wall_now * 1000.0).round() as i64;
        let mut fetch_options = options;
        fetch_options.force_fresh = false;
        nous_picker_usage_with(
            profile_root,
            true,
            false,
            now_ms,
            self.seams.as_ref(),
            &fetch_options,
        )
        .map(|usage| usage.to_payload())
        .unwrap_or(Value::Null)
    }

    fn portal_url(&self, profile_root: &Path, payload: &Value, fallback_suffix: &str) -> String {
        let base = portal_base_from_profile(profile_root);
        absolutize_portal_url(&base, payload.get("portalUrl"))
            .unwrap_or_else(|| format!("{}{}", base.trim_end_matches('/'), fallback_suffix))
    }
}

impl BillingBackend for ProfileBillingBackend {
    fn state(&self, profile_root: &Path) -> Value {
        match self
            .portal
            .get_json(profile_root, "/api/billing/state", 15.0)
        {
            Ok(payload) => {
                let portal_url =
                    Some(self.portal_url(profile_root, &payload, "/billing?topup=open"));
                let state = billing_state_from_payload(&payload, portal_url);
                let usage = self.usage_payload(profile_root, state.logged_in);
                let plan_usage = self.plan_usage_payload(profile_root, state.logged_in);
                serialize_billing_state(&state, usage, plan_usage)
            }
            Err(error) => {
                let state = BillingState {
                    logged_in: false,
                    error: (!error.auth).then(|| error.message.clone()),
                    portal_url: error.portal_url.clone(),
                    ..BillingState::default()
                };
                serialize_billing_state(&state, json!({"available": false}), Value::Null)
            }
        }
    }

    fn usage_bars(&self, profile_root: &Path) -> Value {
        usage_model_json(&self.usage_model(profile_root))
    }

    fn subscription_state(&self, profile_root: &Path) -> Value {
        match self
            .portal
            .get_json(profile_root, "/api/billing/subscription", 15.0)
        {
            Ok(payload) => {
                let base = portal_base_from_profile(profile_root);
                let portal_url = Some(
                    absolutize_portal_url(&base, payload.get("portalUrl"))
                        .unwrap_or_else(|| base.clone()),
                );
                let state = subscription_state_from_payload(&payload, portal_url);
                let usage = self.usage_payload(profile_root, state.logged_in);
                let plan_usage = self.plan_usage_payload(profile_root, state.logged_in);
                serialize_subscription_state(&state, usage, plan_usage)
            }
            Err(_) => serialize_subscription_state(
                &SubscriptionState::default(),
                json!({"available": false}),
                Value::Null,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> Value {
        json!({
            "org": {"id": "o1", "slug": "acme", "name": "Acme", "role": "OWNER"},
            "balanceUsd": "142.5",
            "cliBillingEnabled": true,
            "chargePresets": ["100", "250", "500"],
            "bounds": {"minUsd": "10", "maxUsd": "10000"},
            "card": {"brand": "visa", "last4": "4242", "resolvedVia": "subPin"},
            "paymentMethod": {"kind": "link", "email": "billing@example.com", "resolvedVia": "customerDefault"},
            "monthlyCap": {"limitUsd": "1000", "spentThisMonthUsd": "180", "isDefaultCeiling": true},
            "autoReload": {"enabled": true, "thresholdUsd": "20", "reloadToUsd": "100",
                "card": {"kind": "distinct", "paymentMethodId": "pm1", "brand": "visa", "last4": "1111"}},
            "keepGoingOnCredits": {"enabled": false},
        })
    }

    #[test]
    fn money_parsing_and_formatting_match_upstream_contracts() {
        assert_eq!(parse_money(Some(&json!("142.5"))).as_deref(), Some("142.5"));
        assert_eq!(parse_money(Some(&json!(100))).as_deref(), Some("100"));
        assert_eq!(parse_money(Some(&json!("10.00"))).as_deref(), Some("10.00"));
        assert_eq!(parse_money(Some(&json!(true))), None);
        assert_eq!(parse_money(Some(&json!("abc"))), None);
        assert_eq!(format_money(Some("142.5"), false), "$142.50");
        assert_eq!(format_money(Some("142"), false), "$142");
        assert_eq!(format_money(Some("1000"), true), "$1,000");
        assert_eq!(format_money(Some("142.5"), true), "$142.50");
        assert_eq!(format_money(None, false), "—");
        assert_eq!(format_money(Some("1.005"), false), "$1.00");
        assert_eq!(format_money(Some("1.015"), false), "$1.02");
        assert_eq!(format_money(Some("-1.5"), false), "$-1.50");
    }

    #[test]
    fn billing_state_parser_roles_keep_going_and_nested_shapes() {
        let state =
            billing_state_from_payload(&payload(), Some("https://portal/billing".to_owned()));
        assert!(state.logged_in);
        assert_eq!(state.org_slug.as_deref(), Some("acme"));
        assert_eq!(state.balance_usd.as_deref(), Some("142.5"));
        assert_eq!(state.charge_presets, ["100", "250", "500"]);
        assert_eq!(state.min_usd.as_deref(), Some("10"));
        assert_eq!(state.max_usd.as_deref(), Some("10000"));
        assert!(state.is_admin());
        assert!(state.can_change_plan());
        assert!(state.can_charge());
        assert_eq!(state.keep_going_on_credits, Some(false));
        let card = state.card.as_ref().unwrap();
        assert_eq!(card.masked(), "visa ····4242");
        assert_eq!(
            card.display(),
            "visa ····4242 — the card on your subscription"
        );
        let pm = state.payment_method.as_ref().unwrap();
        assert_eq!(pm.kind, "link");
        assert_eq!(pm.email.as_deref(), Some("billing@example.com"));
        let cap = state.monthly_cap.as_ref().unwrap();
        assert_eq!(cap.limit_usd.as_deref(), Some("1000"));
        assert!(cap.is_default_ceiling);
        let reload = state.auto_reload.as_ref().unwrap();
        assert!(reload.enabled);
        assert_eq!(reload.threshold_usd.as_deref(), Some("20"));
        assert_eq!(reload.card.as_ref().unwrap().kind, "distinct");
        assert_eq!(reload.card.as_ref().unwrap().last4.as_deref(), Some("1111"));

        for (role, raw, is_admin, can_change) in [
            ("OWNER", None, true, true),
            ("ADMIN", None, true, true),
            ("FINANCE_ADMIN", Some(true), false, true),
            ("SECURITY_ADMIN", None, false, false),
            ("MEMBER", None, false, false),
        ] {
            let mut p = payload();
            p["org"]["role"] = json!(role);
            if let Some(raw) = raw {
                p["canChangePlan"] = json!(raw);
            }
            let state = billing_state_from_payload(&p, None);
            assert_eq!(state.is_admin(), is_admin, "{role}");
            assert_eq!(state.can_change_plan(), can_change, "{role}");
            assert_eq!(state.can_change_plan_raw, raw, "{role}");
        }

        for (raw, want) in [
            (json!({"enabled": true}), Some(true)),
            (json!({"enabled": false}), Some(false)),
            (json!({"enabled": "true"}), None),
            (json!({}), None),
            (json!(true), None),
            (Value::Null, None),
        ] {
            let mut p = payload();
            p["keepGoingOnCredits"] = raw;
            assert_eq!(
                billing_state_from_payload(&p, None).keep_going_on_credits,
                want
            );
        }
    }

    #[test]
    fn subscription_payload_parses_tiers_current_pending_and_paid_plan() {
        let raw = json!({
            "org": {"id": "org_1", "name": "Acme", "role": "ADMIN"},
            "context": "team",
            "current": {
                "tierId": "plus",
                "tierName": "Plus",
                "monthlyCredits": "1000",
                "creditsRemaining": "420",
                "cycleEndsAt": "2026-07-01",
                "pendingDowngradeTierName": "Free",
                "pendingDowngradeAt": "2026-07-01",
                "cancelAtPeriodEnd": true,
                "cancellationEffectiveAt": "2026-07-01",
            },
            "tiers": [
                {"tierId": "free", "name": "Free", "tierOrder": 0, "dollarsPerMonthDisplay": "0",
                 "monthlyCredits": "0", "isCurrent": false, "isEnabled": true},
                {"tierId": "plus", "name": "Plus", "tierOrder": 1, "dollarsPerMonthDisplay": "20",
                 "monthlyCredits": "1000", "isCurrent": true, "isEnabled": true}
            ],
        });
        let state = subscription_state_from_payload(&raw, Some("https://p/billing".to_owned()));
        assert!(state.logged_in);
        assert_eq!(state.org_id.as_deref(), Some("org_1"));
        assert_eq!(state.context, "team");
        assert_eq!(state.paid_plan(), Some(true));
        assert!(state.is_admin() && state.can_change_plan());
        let current = state.current.as_ref().unwrap();
        assert_eq!(current.tier_id.as_deref(), Some("plus"));
        assert_eq!(current.monthly_credits.as_deref(), Some("1000"));
        assert_eq!(current.pending_downgrade_tier_name.as_deref(), Some("Free"));
        assert!(current.cancel_at_period_end);
        assert_eq!(state.tiers.len(), 2);
        assert_eq!(state.tiers[0].tier_order, 0);
        assert!(state.tiers[0].is_enabled);

        for (fields, paid) in [
            (json!({}), None),
            (json!({"current": {}}), None),
            (json!({"current": null}), Some(false)),
            (json!({"current": {"tierId": "missing"}}), None),
        ] {
            let mut p = json!({"org": {"id": "org1"}});
            if let Some(object) = fields.as_object() {
                for (key, value) in object {
                    p[key] = value.clone();
                }
            }
            assert_eq!(
                subscription_state_from_payload(&p, None).paid_plan(),
                paid,
                "{fields}"
            );
        }
    }

    #[test]
    fn billing_and_subscription_serializers_emit_wire_strings_and_display_fields() {
        let state = billing_state_from_payload(
            &payload(),
            Some("https://portal/billing?topup=open".to_owned()),
        );
        let wire = serialize_billing_state(
            &state,
            json!({"ok": true, "available": false}),
            json!({"kind": "usage_window"}),
        );
        assert_eq!(wire["ok"], true);
        assert_eq!(wire["balance_usd"], "142.5");
        assert_eq!(wire["balance_display"], "$142.50");
        assert_eq!(wire["charge_presets"], json!(["100", "250", "500"]));
        assert_eq!(wire["card"]["masked"], "visa ····4242");
        assert_eq!(
            wire["card"]["display"],
            "visa ····4242 — the card on your subscription"
        );
        assert_eq!(wire["payment_method"]["kind"], "link");
        assert_eq!(wire["monthly_cap"]["limit_display"], "$1000");
        assert_eq!(wire["auto_reload"]["threshold_display"], "$20");
        assert_eq!(wire["auto_reload"]["card"]["brand"], "visa");
        assert_eq!(wire["keep_going_on_credits"], false);
        assert_eq!(wire["usage"]["available"], false);
        assert_eq!(wire["plan_usage"]["kind"], "usage_window");

        let sub = subscription_state_from_payload(
            &json!({
                "org": {"id": "org1", "name": "Acme"},
                "current": {"tierId": "plus", "tierName": "Plus", "monthlyCredits": "1000",
                    "creditsRemaining": "420", "cycleEndsAt": "2026-07-01",
                    "pendingDowngradeAt": "2026-07-01", "cancellationEffectiveAt": "2026-07-01"},
                "tiers": [{"tierId": "plus", "name": "Plus", "tierOrder": 1,
                    "dollarsPerMonthDisplay": "20", "monthlyCredits": "1000", "isCurrent": true}]
            }),
            Some("https://p/billing".to_owned()),
        );
        let wire = serialize_subscription_state(&sub, json!({"available": false}), Value::Null);
        assert_eq!(wire["paid_plan"], true);
        assert_eq!(wire["tiers"][0]["dollars_per_month_display"], "$20");
        assert_eq!(wire["current"]["pending_downgrade_display"], "Jul 1, 2026");
        assert_eq!(
            wire["current"]["cancellation_effective_display"],
            "Jul 1, 2026"
        );
        assert_eq!(wire["is_admin"], false);
        assert_eq!(wire["can_change_plan"], false);
    }
}
