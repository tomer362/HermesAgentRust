//! Normalized Nous Portal account snapshot, identity-bound TTL cache and entitlement copy, after
//! `hermes_cli/nous_account.py` (and the account-copy half of `hermes_cli/anon_auth.py`).
//!
//! The snapshot is UX gating only: a valid unexpired OAuth JWT is a local snapshot of the paid /
//! tool-pool claims, an opaque or expired token probes `GET <portal>/api/oauth/account`, and a
//! pool-only login falls back to `credential_pool.nous` (portal-OAuth row, then inference-key-only
//! row). Fresh account reads are cached for 60s under `(portal base, token hash)` and the last
//! successful snapshot is bound to the login identity (portal + JWT `sub`/`org_id`, else the token
//! hash) so a profile/login switch never reads another account's snapshot while a same-account
//! token refresh keeps it readable.
//!
//! All I/O, store, clock, guest-policy and token-resolution seams are injectable through
//! [`PortalAccountSeams`] and [`PortalAccountOptions`]; tests never touch the network or process
//! environment.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::pool::Credential;
use crate::usage_gauges::{WindowGauge, all_scope, parse_gauges, paused_for_payment};

pub const DEFAULT_NOUS_PORTAL_URL: &str = crate::oauth::DEFAULT_NOUS_PORTAL_URL;
pub const ACCOUNT_INFO_CACHE_TTL_SECONDS: f64 = 60.0;
pub const ACCOUNT_READ_TIMEOUT_SECONDS: f64 = 8.0;
pub const ACCESS_TOKEN_REFRESH_SKEW_SECONDS: f64 = 60.0;
pub const ANON_ACCOUNT_TIER: &str = "anonymous";
pub const WELCOME_CLAIM_FLAG: &str = "welcome_claim";
/// Every billing / top-up / entitlement surface says exactly this for the free tier.
pub const FREE_TIER_NEEDS_ACCOUNT: &str = "This needs a Nous account. Run `hermes auth upgrade`.";
pub const FREE_TIER_NEEDS_ACCOUNT_CHAT: &str = "This needs a Nous account. Use /login to sign in.";

/// Where a normalized snapshot came from (`NousAccountInfoSource`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NousAccountInfoSource {
    Jwt,
    AccountApi,
    InferenceKey,
    #[default]
    None,
    Error,
}

impl NousAccountInfoSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jwt => "jwt",
            Self::AccountApi => "account_api",
            Self::InferenceKey => "inference_key",
            Self::None => "none",
            Self::Error => "error",
        }
    }
}

/// Why a failed read-only account lookup failed (`BillingLookupFailure`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BillingLookupFailure {
    /// The credential was refused or is missing: sign in again.
    AuthRejected,
    /// Outage, timeout, transport or malformed response: retrying could work.
    Retryable,
}

impl BillingLookupFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthRejected => "auth_rejected",
            Self::Retryable => "retryable",
        }
    }
}

/// A failed account-read/transport error with the classification inputs.
#[derive(Clone, Debug, PartialEq)]
pub struct PortalAccountError {
    pub message: String,
    pub status: Option<u16>,
    pub auth_rejected: bool,
}

impl PortalAccountError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            auth_rejected: false,
        }
    }

    pub fn auth_rejected(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            auth_rejected: true,
        }
    }

    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            auth_rejected: matches!(status, 401 | 403),
        }
    }

    pub fn classify(&self) -> BillingLookupFailure {
        if self.auth_rejected || matches!(self.status, Some(401 | 403)) {
            BillingLookupFailure::AuthRejected
        } else {
            BillingLookupFailure::Retryable
        }
    }
}

impl std::fmt::Display for PortalAccountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PortalAccountError {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousPortalSubscriptionInfo {
    pub plan: Option<String>,
    pub tier: Option<i64>,
    pub monthly_charge: Option<f64>,
    pub monthly_credits: Option<f64>,
    pub current_period_end: Option<String>,
    pub credits_remaining: Option<f64>,
    pub rollover_credits: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousPaidServiceAccessInfo {
    pub allowed: Option<bool>,
    pub paid_access: Option<bool>,
    pub reason: Option<String>,
    pub organisation_id: Option<String>,
    pub effective_at_ms: Option<i64>,
    pub has_active_subscription: Option<bool>,
    pub active_subscription_is_paid: Option<bool>,
    pub subscription_tier: Option<i64>,
    pub subscription_monthly_charge: Option<f64>,
    pub subscription_credits_remaining: Option<f64>,
    pub purchased_credits_remaining: Option<f64>,
    pub total_usable_credits: Option<f64>,
    pub member_spend_cap_exceeded: Option<bool>,
    pub member_spend_cap_usd: Option<f64>,
    pub member_spend_usd: Option<f64>,
    pub member_spend_cap_remaining_usd: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousUsageWindowInfo {
    /// The server's allowance list; `None` when the portal sends none/malformed data.
    pub gauges: Option<Vec<WindowGauge>>,
    /// Featured picks, in order; `None` when absent/unreadable.
    pub featured_model_ids: Option<Vec<String>>,
    pub auto_top_up_enabled: Option<bool>,
    pub paused_reason: Option<String>,
    pub keep_going_on_credits: Option<bool>,
}

impl NousUsageWindowInfo {
    /// Completeness rule shared by picker chrome, `/usage` and the 402 guidance: a readable gauge
    /// list with at least one all-scope allowance.
    pub fn is_complete_window(&self) -> bool {
        self.gauges
            .as_deref()
            .is_some_and(|gauges| !all_scope(gauges).is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousToolAccessInfo {
    pub enabled: bool,
    pub coverage: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousPortalAccountInfo {
    pub logged_in: bool,
    pub source: NousAccountInfoSource,
    pub fresh: bool,
    pub user_id: Option<String>,
    pub org_id: Option<String>,
    pub org_slug: Option<String>,
    pub org_name: Option<String>,
    pub client_id: Option<String>,
    pub product_id: Option<String>,
    pub nous_client: Option<String>,
    pub portal_base_url: Option<String>,
    pub inference_base_url: Option<String>,
    pub inference_credential_present: bool,
    pub credential_source: Option<String>,
    /// JWT expiry, epoch seconds.
    pub expires_at: Option<f64>,
    pub email: Option<String>,
    pub privy_did: Option<String>,
    pub subscription: Option<NousPortalSubscriptionInfo>,
    pub paid_service_access: Option<bool>,
    pub paid_service_access_info: Option<NousPaidServiceAccessInfo>,
    pub tool_access: Option<NousToolAccessInfo>,
    pub usage_window: Option<NousUsageWindowInfo>,
    pub raw_claims: Option<Value>,
    pub raw_account: Option<Value>,
    pub error: Option<String>,
    pub failure: Option<BillingLookupFailure>,
    pub account_tier: Option<String>,
    /// Portal `managed_tools`: `None` means the portal did not say.
    pub managed_tools: Option<bool>,
}

fn normalized_tier(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_ascii_lowercase()
}

impl NousPortalAccountInfo {
    pub fn is_paid(&self) -> bool {
        self.paid_service_access == Some(true)
    }

    /// The free tier: no Nous account behind the login. Compared case- and whitespace-insensitively.
    pub fn is_anonymous_tier(&self) -> bool {
        normalized_tier(self.account_tier.as_deref()) == ANON_ACCOUNT_TIER
    }

    pub fn is_free_tier(&self) -> bool {
        self.paid_service_access == Some(false)
    }

    /// Paid access OR a live free tool pool.
    pub fn tool_gateway_entitled(&self) -> bool {
        self.paid_service_access == Some(true)
            || self
                .tool_access
                .as_ref()
                .is_some_and(|access| access.enabled)
    }

    /// Paid users are entitled everywhere; pool users only where `coverage[category]` is true.
    pub fn tool_gateway_entitled_for(&self, category: &str) -> bool {
        self.paid_service_access == Some(true)
            || self.tool_access.as_ref().is_some_and(|access| {
                access.enabled && access.coverage.get(category).copied() == Some(true)
            })
    }

    /// Only a literal `true` from the portal counts; absent and unknown both read as out.
    pub fn managed_tools_rolled_out(&self) -> bool {
        self.managed_tools == Some(true)
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `_nonblank`: a string with non-whitespace content.
fn nonblank(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// `_coerce_str`: a non-empty JSON string, verbatim (no trimming).
fn coerce_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `_coerce_bool`: only literal JSON booleans.
fn coerce_bool(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

/// `_coerce_num(..., float)`: rejects booleans/null and tries numeric strings.
fn coerce_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// `_coerce_num(..., int)`: rejects booleans/null; floats truncate toward zero.
fn coerce_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// `_coerce_str_tuple`: a JSON array of non-empty strings (order kept, non-strings dropped).
fn coerce_str_tuple(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn coerced_subscription(value: Option<&Value>) -> Option<NousPortalSubscriptionInfo> {
    let object = value?.as_object()?;
    Some(NousPortalSubscriptionInfo {
        plan: coerce_str(object.get("plan")),
        tier: coerce_i64(object.get("tier")),
        monthly_charge: coerce_f64(object.get("monthly_charge")),
        monthly_credits: coerce_f64(object.get("monthly_credits")),
        current_period_end: coerce_str(object.get("current_period_end")),
        credits_remaining: coerce_f64(object.get("credits_remaining")),
        rollover_credits: coerce_f64(object.get("rollover_credits")),
    })
}

fn coerced_paid_service_access(value: Option<&Value>) -> Option<NousPaidServiceAccessInfo> {
    let object = value?.as_object()?;
    Some(NousPaidServiceAccessInfo {
        allowed: coerce_bool(object.get("allowed")),
        paid_access: coerce_bool(object.get("paid_access")),
        reason: coerce_str(object.get("reason")),
        organisation_id: coerce_str(object.get("organisation_id")),
        effective_at_ms: coerce_i64(object.get("effective_at_ms")),
        has_active_subscription: coerce_bool(object.get("has_active_subscription")),
        active_subscription_is_paid: coerce_bool(object.get("active_subscription_is_paid")),
        subscription_tier: coerce_i64(object.get("subscription_tier")),
        subscription_monthly_charge: coerce_f64(object.get("subscription_monthly_charge")),
        subscription_credits_remaining: coerce_f64(object.get("subscription_credits_remaining")),
        purchased_credits_remaining: coerce_f64(object.get("purchased_credits_remaining")),
        total_usable_credits: coerce_f64(object.get("total_usable_credits")),
        member_spend_cap_exceeded: coerce_bool(object.get("member_spend_cap_exceeded")),
        member_spend_cap_usd: coerce_f64(object.get("member_spend_cap_usd")),
        member_spend_usd: coerce_f64(object.get("member_spend_usd")),
        member_spend_cap_remaining_usd: coerce_f64(object.get("member_spend_cap_remaining_usd")),
    })
}

fn coerced_usage_window(value: Option<&Value>) -> Option<NousUsageWindowInfo> {
    let object = value?.as_object()?;
    Some(NousUsageWindowInfo {
        gauges: object.get("gauges").and_then(parse_gauges),
        featured_model_ids: coerce_str_tuple(object.get("featured_model_ids")),
        auto_top_up_enabled: coerce_bool(object.get("auto_top_up_enabled")),
        paused_reason: coerce_str(object.get("paused_reason")),
        keep_going_on_credits: coerce_bool(object.get("keep_going_on_credits")),
    })
}

fn tool_access_from_value(value: Option<&Value>) -> Option<NousToolAccessInfo> {
    let object = value?.as_object()?;
    let mut coverage = BTreeMap::new();
    if let Some(entries) = object.get("coverage").and_then(Value::as_object) {
        for (category, allowed) in entries {
            coverage.insert(category.clone(), allowed.as_bool() == Some(true));
        }
    }
    Some(NousToolAccessInfo {
        enabled: object.get("enabled").and_then(Value::as_bool) == Some(true),
        coverage,
    })
}

/// Decode a JWT payload claim object (`_decode_jwt_claims`).
pub fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.trim().split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine.decode(payload.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.is_object().then_some(value)
}

fn parse_iso_epoch(value: Option<&Value>) -> Option<f64> {
    let text = value?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = if let Some(stripped) = text.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        text.replace(' ', "T")
    };
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|at| at.timestamp_millis() as f64 / 1000.0)
}

fn is_expiring(expires_at: Option<&Value>, skew_seconds: f64, now: f64) -> bool {
    parse_iso_epoch(expires_at).is_none_or(|epoch| epoch <= now + skew_seconds)
}

/// `held_connectors_token`: the bearer a connectors / managed-tools call sends: the profile's
/// token (for a guest the inference one, a superset), else a guest's connectors-only token,
/// preferring one that outlives *skew_seconds*. `skew_seconds = None` also accepts an expiring
/// token (availability probes).
pub fn held_connectors_token(state: &Value, skew_seconds: Option<f64>, now: f64) -> Option<String> {
    if !state.is_object() {
        return None;
    }
    let mut slots: Vec<&Value> = vec![state];
    if crate::oauth::nous::is_guest_state(state)
        && let Some(connectors) = state.get("connectors_token")
    {
        slots.push(connectors);
    }
    let mut held: Vec<(String, Option<&Value>)> = Vec::new();
    for slot in slots {
        if !slot.is_object() {
            continue;
        }
        let Some(token) = slot.get("access_token").and_then(Value::as_str) else {
            continue;
        };
        if token.is_empty() {
            continue;
        }
        held.push((token.to_owned(), slot.get("expires_at")));
    }
    if held.is_empty() {
        return None;
    }
    let skew = skew_seconds.unwrap_or(0.0);
    if let Some((token, _)) = held
        .iter()
        .find(|(_, expires_at)| !is_expiring(*expires_at, skew, now))
    {
        return Some(token.clone());
    }
    if skew_seconds.is_none() {
        return held.into_iter().next().map(|(token, _)| token);
    }
    None
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `_account_identity`: portal + the token's user and org (stable across a refresh); an opaque
/// token falls back to its hash.
pub fn account_identity(access_token: &str, portal_base_url: Option<&str>) -> String {
    let claims = decode_jwt_claims(access_token);
    let sub = claims
        .as_ref()
        .and_then(|claims| claims.get("sub"))
        .filter(|value| nonblank(Some(value)))
        .and_then(Value::as_str);
    let org = claims
        .as_ref()
        .and_then(|claims| claims.get("org_id"))
        .filter(|value| nonblank(Some(value)))
        .and_then(Value::as_str);
    let identity = match (sub, org) {
        (Some(sub), Some(org)) => format!("jwt:{sub}:{org}"),
        _ => sha256_hex(access_token),
    };
    format!("{}:{identity}", portal_base_url.unwrap_or(""))
}

/// `_info_from_valid_jwt`: a local claims snapshot, or `None` when the token is opaque, missing
/// `exp`, or within `min_jwt_ttl_seconds` of expiry.
pub fn info_from_valid_jwt(
    token: &str,
    state: &Value,
    portal_base_url: Option<&str>,
    min_jwt_ttl_seconds: i64,
    now: f64,
) -> Option<NousPortalAccountInfo> {
    let claims = decode_jwt_claims(token)?;
    let exp = coerce_f64(claims.get("exp"))?;
    if exp <= now + min_jwt_ttl_seconds.max(0) as f64 {
        return None;
    }
    let paid_access = coerce_bool(claims.get("paid_access"));
    let access_info = NousPaidServiceAccessInfo {
        allowed: paid_access,
        paid_access,
        organisation_id: coerce_str(claims.get("org_id")),
        subscription_tier: coerce_i64(claims.get("subscription_tier")),
        ..NousPaidServiceAccessInfo::default()
    };
    Some(NousPortalAccountInfo {
        logged_in: true,
        source: NousAccountInfoSource::Jwt,
        fresh: false,
        user_id: coerce_str(claims.get("sub")),
        org_id: coerce_str(claims.get("org_id")),
        client_id: coerce_str(claims.get("client_id"))
            .or_else(|| coerce_str(state.get("client_id"))),
        product_id: coerce_str(claims.get("product_id")),
        nous_client: coerce_str(claims.get("nous_client")),
        portal_base_url: portal_base_url.map(str::to_owned),
        inference_base_url: coerce_str(state.get("inference_base_url")),
        inference_credential_present: true,
        credential_source: coerce_str(state.get("credential_source"))
            .or_else(|| Some("auth_store".to_owned())),
        expires_at: Some(exp),
        paid_service_access: paid_access,
        paid_service_access_info: Some(access_info),
        tool_access: tool_access_from_value(claims.get("tool_access")),
        raw_claims: Some(claims.clone()),
        account_tier: coerce_str(claims.get("account_tier"))
            .or_else(|| coerce_str(state.get("account_tier"))),
        managed_tools: coerce_bool(claims.get("managed_tools")),
        ..NousPortalAccountInfo::default()
    })
}

/// `_info_from_account_payload`: normalize a `/api/oauth/account` payload.
pub fn info_from_account_payload(
    payload: &Value,
    state: &Value,
    portal_base_url: Option<&str>,
) -> NousPortalAccountInfo {
    let user = payload
        .get("user")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let organisation = payload
        .get("organisation")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let access = coerced_paid_service_access(payload.get("paid_service_access"))
        .or_else(|| coerced_paid_service_access(payload.get("paid_service_access_info")));
    let paid_access = payload
        .get("paid_service_access")
        .and_then(Value::as_bool)
        .or_else(|| {
            access.as_ref().and_then(|access| match access.allowed {
                Some(allowed) => Some(allowed),
                None => access.paid_access,
            })
        });
    let user_value = Value::Object(user);
    let org_value = Value::Object(organisation);
    NousPortalAccountInfo {
        logged_in: true,
        source: NousAccountInfoSource::AccountApi,
        fresh: true,
        org_id: coerce_str(org_value.get("id")).or_else(|| {
            access
                .as_ref()
                .and_then(|access| access.organisation_id.clone())
        }),
        org_slug: coerce_str(org_value.get("slug")).or_else(|| coerce_str(payload.get("org_slug"))),
        org_name: coerce_str(org_value.get("name")).or_else(|| coerce_str(payload.get("org_name"))),
        client_id: coerce_str(state.get("client_id")),
        portal_base_url: portal_base_url.map(str::to_owned),
        inference_base_url: coerce_str(state.get("inference_base_url")),
        inference_credential_present: truthy(state.get("access_token"))
            || truthy(state.get("agent_key")),
        credential_source: coerce_str(state.get("credential_source"))
            .or_else(|| Some("auth_store".to_owned())),
        email: coerce_str(user_value.get("email")),
        privy_did: coerce_str(user_value.get("privy_did")),
        subscription: coerced_subscription(payload.get("subscription")),
        paid_service_access: paid_access,
        paid_service_access_info: access,
        tool_access: tool_access_from_value(payload.get("tool_access")),
        usage_window: coerced_usage_window(payload.get("usage_window")),
        raw_account: Some(payload.clone()),
        account_tier: coerce_str(payload.get("account_tier"))
            .or_else(|| coerce_str(user_value.get("account_tier")))
            .or_else(|| coerce_str(state.get("account_tier"))),
        managed_tools: coerce_bool(payload.get("managed_tools")),
        ..NousPortalAccountInfo::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn error_info(
    error: impl Into<String>,
    logged_in: bool,
    failure: BillingLookupFailure,
    portal_base_url: Option<&str>,
    raw_account: Option<Value>,
    account_tier: Option<String>,
) -> NousPortalAccountInfo {
    NousPortalAccountInfo {
        logged_in,
        source: NousAccountInfoSource::Error,
        fresh: false,
        portal_base_url: portal_base_url.map(str::to_owned),
        raw_account,
        error: Some(error.into()),
        failure: Some(failure),
        account_tier,
        ..NousPortalAccountInfo::default()
    }
}

/// Injectable seams for account snapshot reads, credential-pool fallback, guest policy and
/// portal/secret env overrides. The default implementations perform the real read-only profile
/// store access and bounded blocking HTTP probe.
pub trait PortalAccountSeams: Send + Sync {
    /// Read the whole profile `auth.json` object.
    fn auth_document(&self, profile: &Path) -> Result<Option<Value>, PortalAccountError> {
        let document = crate::oauth::store::read_document(profile)
            .map_err(|error| PortalAccountError::retryable(error.to_string()))?;
        Ok(Some(Value::Object(document)))
    }

    /// Read `providers.nous` from the profile auth store.
    fn provider_state(&self, profile: &Path) -> Result<Option<Value>, PortalAccountError> {
        Ok(self
            .auth_document(profile)?
            .and_then(|document| document.get("providers").cloned())
            .and_then(|providers| providers.get("nous").cloned())
            .filter(Value::is_object))
    }

    /// Resolve a refresh-aware access token for the provider state. Defaults to the held token
    /// without network I/O (tests/embedders can inject a refresh seam).
    fn resolve_access_token(
        &self,
        _profile: &Path,
        state: &Value,
        now: f64,
    ) -> Result<String, PortalAccountError> {
        held_connectors_token(state, None, now).ok_or_else(|| {
            PortalAccountError::auth_rejected("Hermes is not logged into Nous Portal.")
        })
    }

    /// Probe `GET <portal_base_url>/api/oauth/account`.
    fn fetch_account(
        &self,
        portal_base_url: &str,
        token: &str,
    ) -> Result<Value, PortalAccountError> {
        fetch_portal_account_http(portal_base_url, token)
    }

    /// `nous.guest` (default true).
    fn guest_allowed(&self, profile: &Path) -> bool {
        guest_allowed_from_config(profile)
    }

    /// Profile/env override lookup (`HERMES_PORTAL_BASE_URL`, `NOUS_PORTAL_BASE_URL`).
    fn env(&self, profile: &Path, name: &str) -> Option<String> {
        hermes_config::credentials::ProfileEnv::load(profile)
            .resolve(name, |variable| std::env::var(variable).ok())
    }
}

/// Real read-only seams (profile auth store, config, profile env, bounded blocking HTTP).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPortalAccountSeams;

impl PortalAccountSeams for DefaultPortalAccountSeams {}

fn guest_allowed_from_config(profile: &Path) -> bool {
    let Ok(raw) = hermes_config::profile_config::read_config(profile) else {
        return false;
    };
    let Ok(config) = hermes_config::document::parse_document(&raw) else {
        return false;
    };
    let Some(nous) = config.get("nous") else {
        return true;
    };
    match nous.as_object() {
        None => true,
        Some(object) => object.get("guest").is_none_or(|value| truthy(Some(value))),
    }
}

fn error_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    if let Some(url) = error.url() {
        text = text.replace(url.as_str(), "<portal>");
    }
    text
}

/// Bounded blocking `GET <portal>/api/oauth/account` (8s timeout, no redirects).
pub fn fetch_portal_account_http(
    portal_base_url: &str,
    token: &str,
) -> Result<Value, PortalAccountError> {
    let base = portal_base_url.trim().trim_end_matches('/');
    if base.is_empty() || token.trim().is_empty() {
        return Err(PortalAccountError::retryable(
            "portal base and access token are required",
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs_f64(ACCOUNT_READ_TIMEOUT_SECONDS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| PortalAccountError::retryable(error_text(&error)))?;
    let response = client
        .get(format!("{base}/api/oauth/account"))
        .header("Accept", "application/json")
        .bearer_auth(token.trim())
        .send()
        .map_err(|error| PortalAccountError::retryable(error_text(&error)))?;
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        return Err(PortalAccountError::http(
            code,
            format!(
                "HTTP Error {code}: {}",
                status.canonical_reason().unwrap_or("")
            ),
        ));
    }
    response
        .json::<Value>()
        .map_err(|error| PortalAccountError::retryable(format!("invalid JSON: {error}")))
}

/// Clock and policy knobs for normalized account resolution.
#[derive(Clone, Debug)]
pub struct PortalAccountOptions {
    pub force_fresh: bool,
    pub min_jwt_ttl_seconds: i64,
    pub wall_now: f64,
    pub monotonic_now: f64,
}

impl Default for PortalAccountOptions {
    fn default() -> Self {
        Self {
            force_fresh: false,
            min_jwt_ttl_seconds: 60,
            wall_now: now_epoch(),
            monotonic_now: monotonic_now(),
        }
    }
}

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn monotonic_now() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

fn portal_base_url_for_state(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    state: Option<&Value>,
) -> Option<String> {
    let value = seams
        .env(profile, "HERMES_PORTAL_BASE_URL")
        .or_else(|| seams.env(profile, "NOUS_PORTAL_BASE_URL"))
        .or_else(|| {
            state
                .and_then(|state| state.get("portal_base_url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?;
    if value.trim().is_empty() {
        return None;
    }
    Some(value.trim().trim_end_matches('/').to_owned())
}

fn guest_without_free_tier(profile: &Path, seams: &dyn PortalAccountSeams, state: &Value) -> bool {
    let guest = crate::oauth::nous::is_guest_state(state);
    if !guest {
        return false;
    }
    let free_inference_active = state.get(WELCOME_CLAIM_FLAG).and_then(Value::as_bool)
        == Some(true)
        && seams.guest_allowed(profile);
    !free_inference_active
}

fn pool_entries(profile: &Path, seams: &dyn PortalAccountSeams) -> Option<Vec<Credential>> {
    let document = seams.auth_document(profile).ok().flatten()?;
    let rows = document.get("credential_pool")?.get("nous")?.as_array()?;
    Some(
        rows.iter()
            .filter(|row| row.is_object())
            .filter_map(|row| serde_json::from_value(row.clone()).ok())
            .collect(),
    )
}

fn pool_entry_timestamp(value: Option<&Value>) -> f64 {
    value
        .and_then(crate::pool::parse_timestamp)
        .filter(|value| *value > 0.0)
        .unwrap_or(0.0)
}

fn select_nous_pool_entry(entries: &[Credential]) -> Option<&Credential> {
    entries.iter().max_by(|left, right| {
        let key = |entry: &Credential| {
            let agent = pool_entry_timestamp(entry.extra.get("agent_key_expires_at"));
            let access = entry
                .expires_at
                .as_ref()
                .and_then(|value| crate::pool::parse_timestamp(&Value::String(value.clone())))
                .filter(|value| *value > 0.0)
                .unwrap_or(0.0);
            let priority = -(entry.priority as f64);
            (agent, access, priority)
        };
        key(left)
            .partial_cmp(&key(right))
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

fn pool_entry_is_portal_oauth(entry: &Credential) -> bool {
    !entry.access_token.trim().is_empty()
        && (entry
            .auth_type
            .trim()
            .to_ascii_lowercase()
            .starts_with("oauth")
            || entry
                .refresh_token
                .as_deref()
                .is_some_and(|token| !token.is_empty()))
}

fn pool_credential_source(entry: &Credential) -> String {
    let label = entry.label.trim();
    format!("pool:{}", if label.is_empty() { "unknown" } else { label })
}

fn pool_entry_inference_url(entry: &Credential) -> Option<String> {
    entry
        .runtime_base_url("nous")
        .or_else(|| entry.inference_base_url.clone())
        .or_else(|| entry.base_url.clone())
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty())
}

fn pool_entry_portal_url(entry: &Credential, fallback: Option<&str>) -> Option<String> {
    entry
        .extra
        .get("portal_base_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| fallback.map(str::to_owned))
}

fn info_from_fetched_account(
    fetch: Result<Value, PortalAccountError>,
    state: &Value,
    portal_base_url: Option<&str>,
    error_logged_in: bool,
) -> NousPortalAccountInfo {
    let account_tier = coerce_str(state.get("account_tier"));
    let payload = match fetch {
        Ok(payload) => payload,
        Err(error) => {
            let failure = error.classify();
            return error_info(
                error.message,
                error_logged_in,
                failure,
                portal_base_url,
                None,
                account_tier,
            );
        }
    };
    let Some(object) = payload.as_object() else {
        return error_info(
            "empty_account_response",
            true,
            BillingLookupFailure::Retryable,
            portal_base_url,
            None,
            account_tier,
        );
    };
    if object.is_empty() {
        return error_info(
            "empty_account_response",
            true,
            BillingLookupFailure::Retryable,
            portal_base_url,
            None,
            account_tier,
        );
    }
    if let Some(error) = object.get("error").and_then(Value::as_str) {
        let message = if error.is_empty() {
            "account_response_error"
        } else {
            error
        }
        .to_owned();
        return error_info(
            message,
            true,
            BillingLookupFailure::Retryable,
            portal_base_url,
            Some(payload.clone()),
            account_tier,
        );
    }
    info_from_account_payload(&payload, state, portal_base_url)
}

fn info_from_oauth_pool(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    options: &PortalAccountOptions,
    portal_base_url: Option<&str>,
) -> Option<NousPortalAccountInfo> {
    let entries = pool_entries(profile, seams)?;
    let entry = select_nous_pool_entry(&entries)?;
    if !pool_entry_is_portal_oauth(entry) {
        return None;
    }
    let access_token = entry.access_token.trim().to_owned();
    let entry_portal = pool_entry_portal_url(entry, portal_base_url);
    let credential_source = pool_credential_source(entry);
    let inference_base_url = pool_entry_inference_url(entry);
    let client_id = entry.extra.get("client_id").cloned();
    let state = json!({
        "access_token": access_token,
        "client_id": client_id,
        "inference_base_url": inference_base_url,
        "agent_key": entry.agent_key.clone(),
        "credential_source": credential_source,
    });
    if !options.force_fresh
        && let Some(info) = info_from_valid_jwt(
            &access_token,
            &state,
            entry_portal.as_deref(),
            options.min_jwt_ttl_seconds,
            options.wall_now,
        )
    {
        return Some(info);
    }
    let fetch = seams.fetch_account(
        entry_portal.as_deref().unwrap_or(DEFAULT_NOUS_PORTAL_URL),
        &access_token,
    );
    Some(info_from_fetched_account(
        fetch,
        &state,
        entry_portal.as_deref(),
        true,
    ))
}

fn info_from_inference_key_pool(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    portal_base_url: Option<&str>,
) -> Option<NousPortalAccountInfo> {
    let entries = pool_entries(profile, seams)?;
    let entry = select_nous_pool_entry(&entries)?;
    if entry.runtime_key().trim().is_empty() && entry.access_token.trim().is_empty() {
        return None;
    }
    Some(NousPortalAccountInfo {
        logged_in: false,
        source: NousAccountInfoSource::InferenceKey,
        fresh: false,
        portal_base_url: pool_entry_portal_url(entry, portal_base_url),
        inference_base_url: pool_entry_inference_url(entry),
        inference_credential_present: true,
        credential_source: Some(pool_credential_source(entry)),
        error: Some("portal_oauth_missing".to_owned()),
        ..NousPortalAccountInfo::default()
    })
}

struct CacheEntry {
    cache_key: String,
    cached_at: f64,
    identity: String,
    info: NousPortalAccountInfo,
}

static ACCOUNT_INFO_CACHE: LazyLock<Mutex<HashMap<PathBuf, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_profile_key(profile: &Path) -> PathBuf {
    std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf())
}

/// Clear the short-lived account-info cache for a profile (tests / embedders).
pub fn reset_nous_portal_account_info_cache(profile: &Path) {
    ACCOUNT_INFO_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&cache_profile_key(profile));
}

fn cached_entry(profile: &Path, cache_key: &str, now: f64) -> Option<NousPortalAccountInfo> {
    let cache = ACCOUNT_INFO_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = cache.get(&cache_profile_key(profile))?;
    if entry.cache_key == cache_key && now - entry.cached_at < ACCOUNT_INFO_CACHE_TTL_SECONDS {
        Some(entry.info.clone())
    } else {
        None
    }
}

fn store_cache(
    profile: &Path,
    cache_key: String,
    identity: String,
    info: &NousPortalAccountInfo,
    now: f64,
) {
    ACCOUNT_INFO_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            cache_profile_key(profile),
            CacheEntry {
                cache_key,
                cached_at: now,
                identity,
                info: info.clone(),
            },
        );
}

#[allow(clippy::too_many_arguments)]
fn fresh_account_info(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    options: &PortalAccountOptions,
    state: &Value,
    portal_base_url: Option<String>,
) -> NousPortalAccountInfo {
    let account_tier = coerce_str(state.get("account_tier"));
    let access_token = match seams.resolve_access_token(profile, state, options.wall_now) {
        Ok(token) => token,
        Err(error) => {
            let failure = error.classify();
            return error_info(
                error.message,
                truthy(state.get("access_token")),
                failure,
                portal_base_url.as_deref(),
                None,
                account_tier,
            );
        }
    };
    let refreshed_state = match seams.provider_state(profile) {
        Ok(Some(state)) if state.is_object() => state,
        Ok(_) => state.clone(),
        Err(error) => {
            let failure = error.classify();
            return error_info(
                error.message,
                truthy(state.get("access_token")),
                failure,
                portal_base_url.as_deref(),
                None,
                account_tier,
            );
        }
    };
    let portal_base_url =
        portal_base_url_for_state(profile, seams, Some(&refreshed_state)).or(portal_base_url);
    let digest = sha256_hex(&access_token);
    let cache_key = format!("{}:{digest}", portal_base_url.as_deref().unwrap_or(""));
    if !options.force_fresh
        && let Some(info) = cached_entry(profile, &cache_key, options.monotonic_now)
    {
        return info;
    }
    let fetch = seams.fetch_account(
        portal_base_url
            .as_deref()
            .unwrap_or(DEFAULT_NOUS_PORTAL_URL),
        &access_token,
    );
    let info = info_from_fetched_account(
        fetch,
        &refreshed_state,
        portal_base_url.as_deref(),
        truthy(refreshed_state.get("access_token")),
    );
    if info.source != NousAccountInfoSource::Error {
        let identity = account_identity(&access_token, portal_base_url.as_deref());
        store_cache(profile, cache_key, identity, &info, options.monotonic_now);
    }
    info
}

/// Resolve the normalized Nous Portal account snapshot through the injected seams.
pub fn get_nous_portal_account_info_with(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    options: &PortalAccountOptions,
) -> NousPortalAccountInfo {
    let state = match seams.provider_state(profile) {
        Ok(Some(state)) => state,
        Ok(None) => json!({}),
        Err(error) => {
            let failure = error.classify();
            return error_info(error.message, false, failure, None, None, None);
        }
    };
    let state = if state.is_object() { state } else { json!({}) };
    let access_token = if guest_without_free_tier(profile, seams, &state) {
        String::new()
    } else {
        held_connectors_token(&state, None, options.wall_now).unwrap_or_default()
    };
    let portal_base_url = portal_base_url_for_state(profile, seams, Some(&state));
    if access_token.is_empty() {
        if let Some(info) =
            info_from_oauth_pool(profile, seams, options, portal_base_url.as_deref())
        {
            return info;
        }
        if let Some(info) = info_from_inference_key_pool(profile, seams, portal_base_url.as_deref())
        {
            return info;
        }
        return NousPortalAccountInfo {
            logged_in: false,
            source: NousAccountInfoSource::None,
            fresh: false,
            portal_base_url,
            ..NousPortalAccountInfo::default()
        };
    }
    if !options.force_fresh
        && let Some(info) = info_from_valid_jwt(
            &access_token,
            &state,
            portal_base_url.as_deref(),
            options.min_jwt_ttl_seconds,
            options.wall_now,
        )
    {
        return info;
    }
    fresh_account_info(profile, seams, options, &state, portal_base_url)
}

/// [`get_nous_portal_account_info_with`] using the real profile store, config and bounded HTTP.
pub fn get_nous_portal_account_info(profile: &Path) -> NousPortalAccountInfo {
    get_nous_portal_account_info_with(
        profile,
        &DefaultPortalAccountSeams,
        &PortalAccountOptions::default(),
    )
}

fn current_account_identity(profile: &Path, seams: &dyn PortalAccountSeams) -> Option<String> {
    let state = seams.provider_state(profile).ok().flatten()?;
    if !state.is_object() {
        return None;
    }
    let access_token = state
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())?;
    let portal_base_url = portal_base_url_for_state(profile, seams, Some(&state));
    Some(account_identity(access_token, portal_base_url.as_deref()))
}

/// Read the cached account snapshot for `profile` without network I/O or token refresh.
/// `any_age` returns the last snapshot past the 60s TTL for plan-shape callers; the snapshot is
/// only served when it still belongs to the current login identity (portal + JWT user/org, or
/// the opaque token hash). Never raises/fetches.
pub fn cached_nous_portal_account_info_at(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    any_age: bool,
    monotonic_now: f64,
) -> Option<NousPortalAccountInfo> {
    let (cached_at, identity, info) = {
        let cache = ACCOUNT_INFO_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache.get(&cache_profile_key(profile))?;
        (entry.cached_at, entry.identity.clone(), entry.info.clone())
    };
    if !any_age && monotonic_now - cached_at >= ACCOUNT_INFO_CACHE_TTL_SECONDS {
        return None;
    }
    let current = current_account_identity(profile, seams);
    if current.is_none() || current != Some(identity) {
        return None;
    }
    Some(info)
}

/// [`cached_nous_portal_account_info_at`] with the real seams and monotonic clock.
pub fn cached_nous_portal_account_info(
    profile: &Path,
    any_age: bool,
) -> Option<NousPortalAccountInfo> {
    cached_nous_portal_account_info_at(
        profile,
        &DefaultPortalAccountSeams,
        any_age,
        monotonic_now(),
    )
}

/// `stored_token_account_info`: the portal account read with the profile's stored Nous token as
/// it is. `None` when signed out, a guest without inference, or a token about to expire. Never
/// refreshes the credential.
pub fn stored_token_account_info_with(
    profile: &Path,
    seams: &dyn PortalAccountSeams,
    options: &PortalAccountOptions,
) -> Option<NousPortalAccountInfo> {
    let state = seams.provider_state(profile).ok().flatten()?;
    if !state.is_object() || guest_without_free_tier(profile, seams, &state) {
        return None;
    }
    let token = held_connectors_token(
        &state,
        Some(ACCESS_TOKEN_REFRESH_SKEW_SECONDS),
        options.wall_now,
    )?;
    let portal_base_url = portal_base_url_for_state(profile, seams, Some(&state));
    let fetch = seams.fetch_account(
        portal_base_url
            .as_deref()
            .unwrap_or(DEFAULT_NOUS_PORTAL_URL),
        &token,
    );
    Some(info_from_fetched_account(
        fetch,
        &state,
        portal_base_url.as_deref(),
        true,
    ))
}

/// [`stored_token_account_info_with`] using the real profile seams and current clock.
pub fn stored_token_account_info(profile: &Path) -> Option<NousPortalAccountInfo> {
    stored_token_account_info_with(
        profile,
        &DefaultPortalAccountSeams,
        &PortalAccountOptions::default(),
    )
}

/// Return the billing URL for a normalized Nous account snapshot.
pub fn nous_portal_billing_url(account_info: Option<&NousPortalAccountInfo>) -> String {
    let base = account_info
        .and_then(|info| info.portal_base_url.as_deref())
        .filter(|base| !base.trim().is_empty())
        .unwrap_or(DEFAULT_NOUS_PORTAL_URL);
    format!("{}/billing", base.trim_end_matches('/'))
}

/// Portal top-up URL (`?topup=open` auto-opens the top-up modal). Prefers the org-pinned
/// `{base}/orgs/{slug}/billing`; falls back to `{base}/billing?topup=open` when `org_slug` is
/// null — never `/orgs/None/billing`.
pub fn nous_portal_topup_url(account_info: Option<&NousPortalAccountInfo>) -> String {
    let billing = nous_portal_billing_url(account_info);
    let base = billing.strip_suffix("/billing").unwrap_or(billing.as_str());
    let slug = account_info
        .and_then(|info| info.org_slug.as_deref())
        .filter(|slug| !slug.trim().is_empty());
    match slug {
        Some(slug) => {
            let encoded: String = slug
                .trim()
                .as_bytes()
                .iter()
                .map(|byte| {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                        char::from(*byte).to_string()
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

/// `credits_action`: with Keep going off, the gateway refuses whatever the balance.
fn credits_action(
    keep_going_on_credits: Option<bool>,
    purchased_micros: Option<i64>,
) -> &'static str {
    let has_balance = purchased_micros.unwrap_or(0) > 0;
    if keep_going_on_credits == Some(false) {
        if has_balance {
            "use_credits"
        } else {
            "add_credits_and_keep_going"
        }
    } else {
        "add_credits"
    }
}

fn no_paid_access_message(
    account_info: &NousPortalAccountInfo,
    capability: &str,
    billing_url: &str,
    in_chat: bool,
) -> String {
    if account_info.is_anonymous_tier() {
        return if in_chat {
            FREE_TIER_NEEDS_ACCOUNT_CHAT
        } else {
            FREE_TIER_NEEDS_ACCOUNT
        }
        .to_owned();
    }
    let access = account_info
        .paid_service_access_info
        .clone()
        .unwrap_or_default();
    let active = access.has_active_subscription;
    let paid = access.active_subscription_is_paid;
    let mut parts = Vec::new();
    for (label, amount) in [
        ("usable", access.total_usable_credits),
        ("subscription", access.subscription_credits_remaining),
        ("purchased", access.purchased_credits_remaining),
    ] {
        if let Some(amount) = amount {
            parts.push(format!("{label} ${amount:.2}"));
        }
    }
    let credit_detail = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    if access.member_spend_cap_exceeded == Some(true) {
        let cap = access.member_spend_cap_usd;
        let spent = access.member_spend_usd;
        let cap_detail = match (cap, spent) {
            (Some(cap), Some(spent)) => format!(
                " Your organisation's per-member spend cap is ${cap:.2} and you've spent ${spent:.2} of it."
            ),
            (Some(cap), None) => {
                format!(" Your organisation's per-member spend cap is ${cap:.2}.")
            }
            _ => String::new(),
        };
        return format!(
            "Your Nous Portal access is paused because you've exceeded the per-member spend cap set by your organisation.{cap_detail}{credit_detail} Ask your organisation admin to raise the member spend cap at {billing_url}, then run `hermes model` to refresh."
        );
    }
    if active == Some(true) && paid == Some(true) {
        return format!(
            "Your Nous Portal credits are exhausted{credit_detail}, so {capability} is unavailable. Top up or renew credits at {billing_url}."
        );
    }
    if active == Some(true) && paid == Some(false) {
        return format!(
            "Your current Nous Portal plan does not include paid service access, so {capability} is unavailable. Upgrade or add credits at {billing_url}."
        );
    }
    if active == Some(false) {
        return format!(
            "Your Nous Portal account has no active subscription or usable credits{credit_detail}, so {capability} is unavailable. Subscribe or add credits at {billing_url}."
        );
    }
    format!(
        "Your Nous Portal account has no usable paid credits{credit_detail}, so {capability} is unavailable. Add credits or update billing at {billing_url}."
    )
}

/// Options for [`format_nous_portal_entitlement_message`].
#[derive(Clone, Debug)]
pub struct EntitlementMessageOptions<'a> {
    pub capability: &'a str,
    pub include_refresh_hint: bool,
    pub coverage_category: Option<&'a str>,
    pub in_chat: bool,
}

impl Default for EntitlementMessageOptions<'_> {
    fn default() -> Self {
        Self {
            capability: "this feature",
            include_refresh_hint: true,
            coverage_category: None,
            in_chat: false,
        }
    }
}

/// User-facing guidance for a missing Nous tool-gateway entitlement; `None` when entitled.
pub fn format_nous_portal_entitlement_message(
    account_info: Option<&NousPortalAccountInfo>,
    options: &EntitlementMessageOptions<'_>,
) -> Option<String> {
    if account_info.is_some_and(NousPortalAccountInfo::is_anonymous_tier) {
        return Some(
            if options.in_chat {
                FREE_TIER_NEEDS_ACCOUNT_CHAT
            } else {
                FREE_TIER_NEEDS_ACCOUNT
            }
            .to_owned(),
        );
    }
    let billing_url = nous_portal_billing_url(account_info);
    if let Some(info) = account_info {
        if let Some(category) = options.coverage_category {
            if info.tool_gateway_entitled_for(category) {
                return None;
            }
            if info.tool_gateway_entitled() {
                return Some(format!(
                    "{} isn't included with your current Nous Portal access. Add credits or a subscription to enable it at {billing_url}.",
                    options.capability
                ));
            }
        } else if info.tool_gateway_entitled() {
            return None;
        }
    }
    let Some(info) = account_info else {
        return Some(format!(
            "Hermes could not verify your Nous Portal entitlement, so {} is unavailable. Run `hermes model` to refresh your login, or check billing at {billing_url}.",
            options.capability
        ));
    };
    if !info.logged_in {
        if info.inference_credential_present {
            return Some(format!(
                "Nous inference credentials are configured, but Hermes cannot verify your Nous Portal paid access for {}. Log in with `hermes model` to enable Portal-managed features. Billing and credits are managed at {billing_url}.",
                options.capability
            ));
        }
        return Some(format!(
            "Log in to Nous Portal to use {}: run `hermes model`. Billing and credits are managed at {billing_url}.",
            options.capability
        ));
    }
    if info.paid_service_access.is_none() {
        let mut detail = format!(
            "Hermes could not verify your Nous Portal paid access, so {} is unavailable.",
            options.capability
        );
        if let Some(error) = info.error.as_deref().filter(|error| !error.is_empty()) {
            detail.push_str(&format!(" Account lookup failed: {error}."));
        }
        if options.include_refresh_hint {
            detail.push_str(" Run `hermes model` to refresh your session.");
        }
        detail.push_str(&format!(" Check billing at {billing_url}."));
        return Some(detail);
    }
    let reason = info
        .paid_service_access_info
        .as_ref()
        .and_then(|access| access.reason.as_deref());
    if reason == Some("account_missing") {
        return Some(format!(
            "Hermes could not find a Nous Portal account or organisation for this login, so {} is unavailable. Run `hermes model` to authenticate again; if the problem persists, contact Nous support.",
            options.capability
        ));
    }
    if reason == Some("no_usable_credits") || info.paid_service_access == Some(false) {
        let mut message =
            no_paid_access_message(info, options.capability, &billing_url, options.in_chat);
        if options.include_refresh_hint && !info.fresh {
            message
                .push_str(" If you recently bought credits, run `hermes model` to refresh Hermes.");
        }
        return Some(message);
    }
    Some(format!(
        "Your Nous Portal account does not currently have paid service access, so {} is unavailable. Add credits or update billing at {billing_url}.",
        options.capability
    ))
}

/// Next step after a usage-window 402; `None` for every account not on a complete usage-window
/// plan (a partial/empty block is treated as absent).
pub fn format_usage_window_block_guidance(
    account_info: Option<&NousPortalAccountInfo>,
) -> Option<String> {
    let info = account_info?;
    let window = info.usage_window.as_ref()?;
    if !window.is_complete_window() {
        return None;
    }
    if let Some(paused) = window
        .paused_reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
    {
        let fix = if paused_for_payment(Some(paused)) {
            "Update your card to restore included usage"
        } else {
            "Included usage is paused"
        };
        return Some(format!(
            "{fix}, or add credits to keep going now: {}",
            nous_portal_billing_url(account_info)
        ));
    }
    let purchased = info
        .paid_service_access_info
        .as_ref()
        .and_then(|access| access.purchased_credits_remaining);
    let purchased_micros = purchased
        .filter(|value| value.is_finite())
        .map(|value| (value * 1_000_000.0) as i64);
    let action = credits_action(window.keep_going_on_credits, purchased_micros);
    let billing_url = nous_portal_billing_url(account_info);
    if action == "use_credits" {
        return Some(format!(
            "Turn on Keep going in /billing topup to use your credits now: {billing_url}"
        ));
    }
    if action == "add_credits_and_keep_going" {
        return Some(format!(
            "Add credits and turn on Keep going in /billing topup to keep going now: {billing_url}"
        ));
    }
    let mut lines = vec![format!(
        "Add credits to keep going now: {}",
        nous_portal_topup_url(account_info)
    )];
    if window.auto_top_up_enabled == Some(false) {
        lines.push(
            "Turn on auto top-up in the same place so this doesn't stop you next time.".to_owned(),
        );
    }
    Some(lines.join("\n"))
}

/// One-line notice for a list the org's policy narrowed, else `""`.
pub fn nous_policy_notice(profile_root: &Path, removed: bool) -> String {
    if !removed || crate::live_pricing::nous_policy_present(profile_root) != Some(true) {
        return String::new();
    }
    "Your organization restricts which models are available — models outside its policy are not listed."
        .to_owned()
}
