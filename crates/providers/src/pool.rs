//! Credential pools: several keys (or OAuth logins) for one provider, rotated on rate limits.
//!
//! Mirrors upstream `agent/credential_pool.py`. Entries live in the profile's `auth.json` under
//! `credential_pool.<provider>`; every other key of that file is preserved byte-for-byte in
//! meaning. Selection follows `credential_pool_strategies.<provider>` (`fill_first` by default,
//! `round_robin`, `random`, `least_used`), counts each pick in `request_count`, and skips entries
//! in cooldown. A 401/402/429 marks the entry that issued the request exhausted for upstream's
//! TTL (401: 5 minutes, otherwise an hour, a sole credential only a minute unless the failure is
//! billing) and rotates to the next usable one. A credential whose OAuth grant is gone is `dead`
//! and stays out of rotation; a manual dead entry is pruned after a day.
//!
//! `auth.json` read-modify-write transactions take the cross-process auth-store lock
//! (`crate::auth_store::AuthStoreLock`), and `load` seeds environment variables and stored OAuth
//! singletons into the pool (honoring `suppressed_sources`). Pools also support soft leases
//! (`acquire_lease`, default `max_concurrent = 1`) and per-model cooldowns recorded from
//! classifier verdicts (`classifier::classify_failure`).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::auth_store::AuthStoreLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const AUTH_TYPE_API_KEY: &str = "api_key";
pub const AUTH_TYPE_OAUTH: &str = "oauth";
pub const SOURCE_MANUAL: &str = "manual";
pub const STATUS_OK: &str = "ok";
pub const STATUS_EXHAUSTED: &str = "exhausted";
pub const STATUS_DEAD: &str = "dead";
/// The pool-key prefix of a legacy (unkeyed) custom provider.
pub const CUSTOM_POOL_PREFIX: &str = "custom:";

const EXHAUSTED_TTL_401_SECONDS: f64 = 5.0 * 60.0;
const EXHAUSTED_TTL_429_SECONDS: f64 = 60.0 * 60.0;
const EXHAUSTED_TTL_DEFAULT_SECONDS: f64 = 60.0 * 60.0;
const EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS: f64 = 60.0;
const DEAD_MANUAL_PRUNE_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;

/// How the next credential is picked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Strategy {
    #[default]
    FillFirst,
    RoundRobin,
    Random,
    LeastUsed,
}

impl Strategy {
    /// The config spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::FillFirst => "fill_first",
            Self::RoundRobin => "round_robin",
            Self::Random => "random",
            Self::LeastUsed => "least_used",
        }
    }

    /// `credential_pool_strategies.<provider>` from a parsed `config.yaml`; anything unknown is
    /// `fill_first`, as upstream's `get_pool_strategy`.
    pub fn from_config(config: &Value, provider: &str) -> Self {
        let named = config
            .get("credential_pool_strategies")
            .and_then(|strategies| strategies.get(provider))
            .and_then(Value::as_str)
            .map(|text| text.trim().to_ascii_lowercase());
        match named.as_deref() {
            Some("round_robin") => Self::RoundRobin,
            Some("random") => Self::Random,
            Some("least_used") => Self::LeastUsed,
            _ => Self::FillFirst,
        }
    }

    /// The strategy the profile at `profile_root` configures for `provider`.
    pub fn for_profile(profile_root: &Path, provider: &str) -> Self {
        hermes_config::profile_config::read_config(profile_root)
            .ok()
            .and_then(|text| hermes_config::document::parse_document(&text).ok())
            .map(|config| Self::from_config(&config, provider))
            .unwrap_or_default()
    }
}

/// One pooled credential, as `PooledCredential.to_dict` writes it. `Debug` never shows secrets.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct Credential {
    #[serde(default = "new_id")]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    #[serde(default)]
    pub priority: i64,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default, deserialize_with = "epoch_or_iso")]
    pub last_status_at: Option<f64>,
    #[serde(default)]
    pub last_error_code: Option<u16>,
    #[serde(default)]
    pub last_error_reason: Option<String>,
    #[serde(default)]
    pub last_error_message: Option<String>,
    #[serde(default, deserialize_with = "epoch_or_iso")]
    pub last_error_reset_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_key: Option<String>,
    #[serde(default)]
    pub request_count: u64,
    /// Keys the port does not model (`token_type`, `scope`, `client_id`, `portal_base_url`, ...),
    /// carried through unchanged.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("auth_type", &self.auth_type)
            .field("priority", &self.priority)
            .field("source", &self.source)
            .field("last_status", &self.last_status)
            .field("last_error_code", &self.last_error_code)
            .field("request_count", &self.request_count)
            .finish_non_exhaustive()
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..6].to_owned()
}

fn default_auth_type() -> String {
    AUTH_TYPE_API_KEY.to_owned()
}

fn default_source() -> String {
    SOURCE_MANUAL.to_owned()
}

/// `_parse_absolute_timestamp`: epoch seconds, or an ISO-8601 string.
fn epoch_or_iso<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    Ok(parse_timestamp(&Value::deserialize(deserializer)?))
}

pub(crate) fn parse_timestamp(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|value| *value > 0.0),
        Value::String(text) => {
            let text = text.trim();
            if let Ok(number) = text.parse::<f64>() {
                return (number > 0.0).then_some(number);
            }
            chrono::DateTime::parse_from_rfc3339(&text.replace(' ', "T"))
                .ok()
                .map(|at| at.timestamp_millis() as f64 / 1000.0)
        }
        _ => None,
    }
}

impl Credential {
    /// A manually added API key.
    pub fn api_key(label: String, token: String, base_url: Option<String>) -> Self {
        Self {
            id: new_id(),
            label,
            auth_type: AUTH_TYPE_API_KEY.to_owned(),
            priority: 0,
            source: SOURCE_MANUAL.to_owned(),
            access_token: token,
            refresh_token: None,
            last_status: None,
            last_status_at: None,
            last_error_code: None,
            last_error_reason: None,
            last_error_message: None,
            last_error_reset_at: None,
            base_url,
            expires_at: None,
            last_refresh: None,
            inference_base_url: None,
            agent_key: None,
            request_count: 0,
            extra: Map::new(),
        }
    }

    /// The key requests carry: Nous keeps its inference credential in `agent_key`, which must
    /// be a usable NAS invoke JWT (scope `inference:invoke`, not near expiry). A JWT-shaped
    /// `agent_key` that fails validation falls back to a usable `access_token`; legacy plain
    /// tokens (fixtures / older logins) keep their historical behavior.
    pub fn runtime_key(&self) -> &str {
        if let Some(agent_key) = self
            .agent_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            if !is_jwt_shaped(agent_key) {
                return self
                    .agent_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .unwrap_or(&self.access_token);
            }
            let hint_expires = self
                .extra
                .get("agent_key_expires_at")
                .and_then(Value::as_str);
            let hint_obtained = self
                .extra
                .get("agent_key_obtained_at")
                .and_then(Value::as_str);
            if nous_invoke_jwt_usable(
                agent_key,
                self.extra.get("scope"),
                hint_expires,
                hint_obtained,
                now(),
            ) {
                return agent_key;
            }
        }
        let access = self.access_token.trim();
        if access.is_empty() {
            return "";
        }
        let nous_hint = self
            .extra
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|provider| provider.eq_ignore_ascii_case("nous"))
            || self.extra.contains_key("agent_key")
            || self
                .extra
                .get("scope")
                .is_some_and(|scope| scope_text_contains(scope, "inference:invoke"));
        if nous_hint && is_jwt_shaped(access) {
            if nous_invoke_jwt_usable(
                access,
                self.extra.get("scope"),
                self.expires_at.as_deref(),
                self.extra
                    .get("obtained_at")
                    .and_then(Value::as_str)
                    .or(self.last_refresh.as_deref()),
                now(),
            ) {
                return self.access_token.trim();
            }
            return "";
        }
        &self.access_token
    }

    /// `PooledCredential.runtime_base_url`: Nous routes to its inference URL when recorded;
    /// other providers use the row's base URL. Trimmed trailing slash, empty ignored.
    pub fn runtime_base_url(&self, provider: &str) -> Option<String> {
        let url = match provider {
            "nous" => self
                .inference_base_url
                .as_deref()
                .or(self.base_url.as_deref()),
            _ => self.base_url.as_deref(),
        }?;
        let trimmed = url.trim().trim_end_matches('/');
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn clear_status(&mut self) {
        self.last_status = None;
        self.last_status_at = None;
        self.last_error_code = None;
        self.last_error_reason = None;
        self.last_error_message = None;
        self.last_error_reset_at = None;
    }

    fn is_manual(&self) -> bool {
        let source = self.source.trim().to_ascii_lowercase();
        source == SOURCE_MANUAL || source.starts_with("manual:")
    }

    /// When an exhausted entry may be used again (`_exhausted_until`).
    pub fn exhausted_until(&self, sole_credential: bool) -> Option<f64> {
        if self.last_status.as_deref() != Some(STATUS_EXHAUSTED) {
            return None;
        }
        if let Some(reset_at) = self.last_error_reset_at {
            return Some(reset_at);
        }
        let failure_reason = self
            .extra
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if failure_reason == FAILURE_REASON_BILLING_UNVERIFIED && self.last_error_code != Some(402)
        {
            let base = if self.last_error_code == Some(429) {
                EXHAUSTED_TTL_429_SECONDS
            } else {
                EXHAUSTED_TTL_DEFAULT_SECONDS
            };
            return self
                .last_status_at
                .map(|at| at + base.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS));
        }
        let billing = failure_reason == FAILURE_REASON_BILLING;
        self.last_status_at
            .map(|at| at + exhausted_ttl(self.last_error_code, sole_credential, billing))
    }
}

/// Longest a usage allowance can run; farther-out model benches are entitlement benches
/// (`MODEL_USAGE_WINDOW_CAP_SECONDS`).
pub const MODEL_USAGE_WINDOW_CAP_SECONDS: f64 = 32.0 * 24.0 * 60.0 * 60.0;
pub const COOLDOWN_KIND_ENTITLEMENT: &str = "entitlement";
pub const COOLDOWN_KIND_WINDOW: &str = "window";

/// What a picker should say about a pool's rate limits (`CredentialPool.limit_state`).
#[derive(Clone, Debug, PartialEq)]
pub enum PoolLimitState {
    /// Every live entry is benched credential-wide; resets at this epoch second.
    Account { resets_at: f64 },
    /// Only these models are blocked on every usable entry; model → reset epoch second.
    Models {
        models: std::collections::BTreeMap<String, f64>,
    },
}

impl Credential {
    /// Whether this entry's cooldown for `model` is a plan entitlement (the plan lacks the
    /// model) rather than a rate window (`is_entitlement_bench`).
    pub fn is_entitlement_bench(&self, model: &str, until: f64, now: f64) -> bool {
        let kind = self
            .extra
            .get("model_cooldown_kinds")
            .and_then(|kinds| kinds.get(model))
            .and_then(Value::as_str);
        match kind {
            Some(COOLDOWN_KIND_ENTITLEMENT) => true,
            Some(COOLDOWN_KIND_WINDOW) => false,
            _ => until - now > MODEL_USAGE_WINDOW_CAP_SECONDS,
        }
    }

    /// Active per-model cooldown for `model` (including entitlement benches: the plan cannot
    /// serve that model), or any active non-entitlement model window when `None` (a model-less
    /// caller must stay usable on a login whose plan merely lacks one model).
    pub fn model_cooldown_until(&self, model: Option<&str>, now: f64) -> Option<f64> {
        let cooldowns = self.extra.get("model_cooldowns")?.as_object()?;
        if let Some(model) = model {
            let until = cooldowns.get(model)?.as_f64()?;
            return (until > now).then_some(until);
        }
        cooldowns
            .iter()
            .filter_map(|(name, value)| {
                let until = value.as_f64()?;
                (until > now && !self.is_entitlement_bench(name, until, now)).then_some(until)
            })
            .fold(None, |max: Option<f64>, until| {
                Some(max.map_or(until, |m| m.max(until)))
            })
    }
}

/// `_exhausted_ttl`.
fn exhausted_ttl(code: Option<u16>, sole_credential: bool, billing: bool) -> f64 {
    if code == Some(401) {
        return EXHAUSTED_TTL_401_SECONDS;
    }
    let base = if code == Some(429) {
        EXHAUSTED_TTL_429_SECONDS
    } else {
        EXHAUSTED_TTL_DEFAULT_SECONDS
    };
    if sole_credential && !(code == Some(402) || billing) {
        return base.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS);
    }
    base
}

/// Seconds since the epoch.
pub fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// The profile's `auth.json`.
pub fn auth_path(profile_root: &Path) -> PathBuf {
    profile_root.join("auth.json")
}

/// The pool key of a custom provider: its `providers:` slug, else `custom:<name>`.
pub fn custom_pool_key(name: &str, provider_key: Option<&str>) -> String {
    match provider_key.map(str::trim).filter(|key| !key.is_empty()) {
        Some(key) => key.to_owned(),
        None => format!(
            "{CUSTOM_POOL_PREFIX}{}",
            name.trim().to_lowercase().replace(' ', "-")
        ),
    }
}

/// The pool a model route draws from: a custom route's own key, else the configured provider's
/// normalized name (`auto` and unset select none).
pub fn route_pool_key(
    provider: Option<&str>,
    route: Option<&crate::custom::Route>,
) -> Option<String> {
    if let Some(route) = route {
        return Some(route.pool_key.clone());
    }
    let provider = provider?.trim();
    if provider.is_empty() || provider.eq_ignore_ascii_case("auto") {
        return None;
    }
    let normalized = hermes_config::providers::normalize_name(provider);
    Some(
        crate::registry::route_profile(&normalized)
            .map_or(normalized.clone(), |profile| profile.name.to_owned()),
    )
}

/// Lease a credential from the pool `key` names, when it has one. A pool that cannot be read is
/// reported and skipped, so the configured key stays in charge.
pub fn lease(profile_root: &Path, key: Option<&str>) -> Option<Binding> {
    let key = key?;
    match Binding::attach_or_stored(profile_root, key) {
        Ok(binding) => binding,
        Err(error) => {
            eprintln!("credential pool: could not read the {key} pool: {error}");
            None
        }
    }
}

/// `clear_provider_auth`: drop `providers.<p>` and `credential_pool.<p>` from `auth.json`, and
/// `active_provider` when it names `provider`. `provider` of `None` targets the active provider.
/// Returns the provider acted on and whether anything was cleared (`None` when there was no
/// provider to target).
pub fn clear_provider_auth(
    profile_root: &Path,
    provider: Option<&str>,
) -> io::Result<Option<(String, bool)>> {
    let _lock = AuthStoreLock::acquire(profile_root).ok();
    let path = auth_path(profile_root);
    let mut document = read_document(&path)?;
    let target = match provider {
        Some(provider) => provider.to_owned(),
        None => match document.get("active_provider").and_then(Value::as_str) {
            Some(active) if !active.is_empty() => active.to_owned(),
            _ => return Ok(None),
        },
    };
    let mut cleared = false;
    for section in ["providers", "credential_pool"] {
        if let Some(entries) = document.get_mut(section).and_then(Value::as_object_mut)
            && entries.remove(&target).is_some()
        {
            cleared = true;
        }
    }
    if document.get("active_provider").and_then(Value::as_str) == Some(target.as_str()) {
        document.insert("active_provider".to_owned(), Value::Null);
        cleared = true;
    }
    if cleared {
        write_document(&path, &document)?;
    }
    Ok(Some((target, cleared)))
}

fn suppressed_list<'a>(
    document: &'a mut Map<String, Value>,
    provider: &str,
) -> Option<&'a mut Vec<Value>> {
    document
        .get_mut("suppressed_sources")?
        .as_object_mut()?
        .get_mut(provider)?
        .as_array_mut()
}

/// `suppress_credential_source`: mark `source` so it is not re-seeded into `provider`'s pool.
pub fn suppress_credential_source(
    profile_root: &Path,
    provider: &str,
    source: &str,
) -> io::Result<()> {
    let _lock = AuthStoreLock::acquire(profile_root).ok();
    let path = auth_path(profile_root);
    let mut document = read_document(&path)?;
    let section = document
        .entry("suppressed_sources")
        .or_insert_with(|| Value::Object(Map::new()));
    if !section.is_object() {
        *section = Value::Object(Map::new());
    }
    if let Some(section) = section.as_object_mut() {
        let list = section
            .entry(provider)
            .or_insert_with(|| Value::Array(Vec::new()));
        if !list.is_array() {
            *list = Value::Array(Vec::new());
        }
        if let Some(list) = list.as_array_mut()
            && !list.iter().any(|item| item.as_str() == Some(source))
        {
            list.push(Value::String(source.to_owned()));
        }
    }
    write_document(&path, &document)
}

/// `suppressed_credential_sources`: every source suppressed for `provider`.
pub fn suppressed_sources(profile_root: &Path, provider: &str) -> io::Result<Vec<String>> {
    let mut document = read_document(&auth_path(profile_root))?;
    Ok(suppressed_list(&mut document, provider)
        .map(|list| {
            list.iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| item.to_string(), str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default())
}

/// `is_source_suppressed`.
pub fn is_source_suppressed(profile_root: &Path, provider: &str, source: &str) -> bool {
    suppressed_sources(profile_root, provider).is_ok_and(|list| list.iter().any(|s| s == source))
}

/// `unsuppress_credential_source`: whether a marker was cleared. Empty lists and an empty
/// section are dropped.
pub fn unsuppress_credential_source(
    profile_root: &Path,
    provider: &str,
    source: &str,
) -> io::Result<bool> {
    let _lock = AuthStoreLock::acquire(profile_root).ok();
    let path = auth_path(profile_root);
    let mut document = read_document(&path)?;
    let Some(list) = suppressed_list(&mut document, provider) else {
        return Ok(false);
    };
    let before = list.len();
    list.retain(|item| item.as_str() != Some(source));
    if list.len() == before {
        return Ok(false);
    }
    let emptied = list.is_empty();
    if emptied
        && let Some(section) = document
            .get_mut("suppressed_sources")
            .and_then(Value::as_object_mut)
    {
        section.remove(provider);
        if section.is_empty() {
            document.remove("suppressed_sources");
        }
    }
    write_document(&path, &document)?;
    Ok(true)
}

/// `get_active_provider`.
pub fn active_provider(profile_root: &Path) -> io::Result<Option<String>> {
    Ok(read_document(&auth_path(profile_root))?
        .get("active_provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty())
        .map(str::to_owned))
}

fn is_manual_source(source: &str) -> bool {
    let normalized = source.trim().to_lowercase();
    normalized == SOURCE_MANUAL || normalized.starts_with("manual:")
}

/// `_ANTHROPIC_SOURCE_RANK`.
fn anthropic_source_rank(source: &str) -> usize {
    match source {
        "env:ANTHROPIC_TOKEN" => 0,
        "env:CLAUDE_CODE_OAUTH_TOKEN" => 1,
        "hermes_pkce" => 2,
        "claude_code" => 3,
        "env:ANTHROPIC_API_KEY" => 4,
        _ => 5,
    }
}

/// `_normalize_pool_priorities`: anthropic keeps manually added credentials ahead of seeded
/// ones (seeded ordered by source rank, priority, label). Returns whether anything changed.
pub fn normalize_priorities(provider: &str, entries: &mut [Credential]) -> bool {
    if provider != "anthropic" {
        return false;
    }
    let mut manual: Vec<usize> = (0..entries.len())
        .filter(|&i| is_manual_source(&entries[i].source))
        .collect();
    manual.sort_by_key(|&i| entries[i].priority);
    let mut seeded: Vec<usize> = (0..entries.len())
        .filter(|&i| !is_manual_source(&entries[i].source))
        .collect();
    seeded.sort_by(|&a, &b| {
        (
            anthropic_source_rank(&entries[a].source),
            entries[a].priority,
            &entries[a].label,
        )
            .cmp(&(
                anthropic_source_rank(&entries[b].source),
                entries[b].priority,
                &entries[b].label,
            ))
    });
    let mut changed = false;
    for (new_priority, index) in manual.into_iter().chain(seeded).enumerate() {
        let new_priority = i64::try_from(new_priority).unwrap_or(i64::MAX);
        if entries[index].priority != new_priority {
            entries[index].priority = new_priority;
            changed = true;
        }
    }
    changed
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine.decode(payload.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.is_object().then_some(value)
}

fn is_jwt_shaped(token: &str) -> bool {
    token.matches('.').count() == 2 && decode_jwt_claims(token).is_some()
}

fn scope_contains(value: &Value, wanted: &str) -> bool {
    match value {
        Value::String(text) => text
            .replace(',', " ")
            .split_whitespace()
            .any(|scope| scope == wanted),
        Value::Array(items) => items.iter().any(|item| scope_contains(item, wanted)),
        _ => false,
    }
}

fn scope_text_contains(value: &Value, wanted: &str) -> bool {
    scope_contains(value, wanted)
}

const NOUS_INVOKE_JWT_MIN_TTL_SECONDS: f64 = 120.0;

/// `_nous_invoke_jwt_status(...) is None`: a Nous NAS invoke JWT with `inference:invoke`
/// scope and enough remaining lifetime. Expiry is judged by the token's issued lifetime when
/// `iat` and its local arrival stamp are both known.
fn nous_invoke_jwt_usable(
    token: &str,
    scope: Option<&Value>,
    expires_at: Option<&str>,
    obtained_at: Option<&str>,
    now: f64,
) -> bool {
    let Some(claims) = decode_jwt_claims(token) else {
        return false;
    };
    let has_scope = scope.is_some_and(|value| scope_contains(value, "inference:invoke"))
        || claims
            .get("scope")
            .is_some_and(|value| scope_contains(value, "inference:invoke"))
        || claims
            .get("scp")
            .is_some_and(|value| scope_contains(value, "inference:invoke"));
    if !has_scope {
        return false;
    }
    let exp = claims.get("exp").and_then(Value::as_f64);
    let iat = claims.get("iat").and_then(Value::as_f64);
    let deadline = match (exp, iat) {
        (Some(exp), Some(iat)) if exp > iat => {
            let received =
                obtained_at.and_then(|text| parse_timestamp(&Value::String(text.to_owned())));
            match received {
                Some(received) => Some(received + (exp - iat)),
                None => Some(exp),
            }
        }
        (Some(exp), _) => Some(exp),
        _ => None,
    };
    match deadline {
        Some(deadline) => deadline > now + NOUS_INVOKE_JWT_MIN_TTL_SECONDS,
        None => expires_at
            .and_then(|text| parse_timestamp(&Value::String(text.to_owned())))
            .is_some_and(|deadline| deadline > now + NOUS_INVOKE_JWT_MIN_TTL_SECONDS),
    }
}

/// `label_from_token`: the email-like claim of a JWT access token, else `fallback`.
pub fn label_from_token(token: &str, fallback: &str) -> String {
    fn decode(segment: &str) -> Option<Vec<u8>> {
        let mut bits = 0u32;
        let mut count = 0;
        let mut out = Vec::new();
        for byte in segment.trim_end_matches('=').bytes() {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'-' | b'+' => 62,
                b'_' | b'/' => 63,
                _ => return None,
            };
            bits = (bits << 6) | u32::from(value);
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push(u8::try_from((bits >> count) & 0xff).ok()?);
            }
        }
        Some(out)
    }
    let claims: Option<Value> = token
        .split('.')
        .nth(1)
        .and_then(decode)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    ["email", "preferred_username", "upn"]
        .iter()
        .find_map(|key| {
            claims
                .as_ref()
                .and_then(|claims| claims.get(*key))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| fallback.to_owned())
}

/// One provider's pool, loaded from `auth.json`.
#[derive(Debug)]
pub struct Pool {
    path: PathBuf,
    root_path: Option<PathBuf>,
    borrowed_single_use: bool,
    borrowed_singleton: bool,
    provider: String,
    strategy: Strategy,
    entries: Vec<Credential>,
    max_concurrent: usize,
}

fn read_document(path: &Path) -> io::Result<Map<String, Value>> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Map::new()),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a JSON object", path.display()),
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error),
    }
}

/// Atomic replace with owner-only permissions (`atomic_json_write(mode=0o600)`).
fn write_document(path: &Path, document: &Map<String, Value>) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, document)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;
    }
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl Pool {
    /// Load `provider`'s entries (sorted by priority) from the profile's `auth.json`, seeding
    /// environment variables and stored OAuth singletons when present.
    pub fn load(profile_root: &Path, provider: &str, strategy: Strategy) -> io::Result<Self> {
        Self::load_with_env(profile_root, provider, strategy, &|name| {
            hermes_config::credentials::secret(name)
        })
    }

    /// [`Pool::load`] with an injectable environment resolver (tests use a map instead of the
    /// process environment).
    pub fn load_with_env(
        profile_root: &Path,
        provider: &str,
        strategy: Strategy,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> io::Result<Self> {
        let path = auth_path(profile_root);
        let root_path =
            fork::root_auth_path(profile_root).filter(|root| !fork::same_store(&path, root));
        let single_use = fork::is_single_use(provider);
        if single_use {
            let _ = fork::heal_forked_single_use_grants(profile_root, provider);
        }
        let parse_entries = |document: &Map<String, Value>| {
            let rows = document
                .get("credential_pool")
                .and_then(|pools| pools.get(provider))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut entries: Vec<Credential> = rows
                .into_iter()
                .filter(Value::is_object)
                .filter_map(|row| serde_json::from_value(row).ok())
                .collect();
            entries.sort_by_key(|entry| entry.priority);
            entries
        };
        let mut document = read_document(&path)?;
        let local_has_rows = document
            .get("credential_pool")
            .and_then(|pools| pools.get(provider))
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty());
        let mut entries = parse_entries(&document);
        let mut borrowed = false;
        let mut borrowed_single_use = false;
        let mut borrowed_singleton = false;
        if !local_has_rows && let Some(root_path) = root_path.as_ref() {
            let root_document = read_document(root_path).unwrap_or_default();
            let root_entries = parse_entries(&root_document);
            if !root_entries.is_empty() {
                entries = root_entries;
                borrowed = true;
                borrowed_single_use = single_use;
            } else if single_use {
                // Root's login may live only in its persisted singleton with no pool rows yet;
                // borrow it read-only in memory so writes still land in root.
                let root_dir = root_path.parent().unwrap_or_else(|| Path::new("."));
                let seeded = seeding::seed_root_singleton(root_dir, &root_document, provider, env);
                if !seeded.is_empty() {
                    entries = seeded;
                    borrowed = true;
                    borrowed_single_use = true;
                    borrowed_singleton = true;
                }
            }
        }
        let mut pool = Self {
            path,
            root_path,
            borrowed_single_use,
            borrowed_singleton,
            provider: provider.to_owned(),
            strategy,
            entries,
            max_concurrent: lease::DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL,
        };
        if !borrowed
            && seeding::seed_pool(
                profile_root,
                &pool.provider,
                &mut pool.entries,
                &document,
                env,
            )
        {
            // Re-read under the cross-process lock so concurrent seeders/rotations merge cleanly.
            let _lock = AuthStoreLock::acquire(profile_root).ok();
            document = read_document(&pool.path)?;
            pool.entries = parse_entries(&document);
            if seeding::seed_pool(
                profile_root,
                &pool.provider,
                &mut pool.entries,
                &document,
                env,
            ) {
                pool.persist()?;
            }
        }
        Ok(pool)
    }

    /// Soft lease cap per credential (`DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL` by default).
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    /// Override the soft lease cap (values below one are raised to one).
    pub fn set_max_concurrent(&mut self, value: usize) {
        self.max_concurrent = value.max(1);
    }

    /// Directory whose auth store owns this pool's credentials: root for a borrowing profile,
    /// else the active profile. Rotation write-through uses this so borrowed root singletons
    /// (`.anthropic_oauth.json`, `providers.<id>`) update at root instead of materializing a
    /// profile copy.
    pub(super) fn auth_write_root(&self) -> PathBuf {
        if self.borrowed_single_use
            && let Some(root_path) = self.root_path.as_ref()
            && let Some(dir) = root_path.parent()
        {
            return dir.to_path_buf();
        }
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn reload(&mut self) -> io::Result<()> {
        if self.borrowed_singleton {
            return Ok(());
        }
        let source = if self.borrowed_single_use {
            self.root_path.as_deref().unwrap_or(&self.path)
        } else {
            &self.path
        };
        let document = read_document(source)?;
        let rows = document
            .get("credential_pool")
            .and_then(|pools| pools.get(&self.provider))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut entries: Vec<Credential> = rows
            .into_iter()
            .filter(Value::is_object)
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        entries.sort_by_key(|entry| entry.priority);
        self.entries = entries;
        Ok(())
    }

    fn persist(&self) -> io::Result<()> {
        if self.borrowed_single_use
            && let Some(root_path) = self.root_path.as_ref()
        {
            return fork::update_root_pool_rows(root_path, &self.provider, &self.entries);
        }
        let mut document = read_document(&self.path)?;
        let pools = document
            .entry("credential_pool")
            .or_insert_with(|| Value::Object(Map::new()));
        if !pools.is_object() {
            *pools = Value::Object(Map::new());
        }
        let rows = self
            .entries
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(pools) = pools.as_object_mut() {
            pools.insert(self.provider.clone(), Value::Array(rows));
        }
        write_document(&self.path, &document)
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Read-only limit summary for `models` (`CredentialPool.limit_state`). Never clears or
    /// persists a cooldown.
    pub fn limit_state(&self, models: &[String], now: f64) -> Option<PoolLimitState> {
        let live: Vec<&Credential> = self
            .entries
            .iter()
            .filter(|entry| entry.last_status.as_deref() != Some(STATUS_DEAD))
            .collect();
        let sole = live.len() <= 1;
        let benched: std::collections::BTreeMap<&str, f64> = live
            .iter()
            .filter_map(|entry| {
                entry
                    .exhausted_until(sole)
                    .filter(|until| *until > now)
                    .map(|until| (entry.id.as_str(), until))
            })
            .collect();
        if !live.is_empty() && benched.len() == live.len() {
            let resets_at = benched.values().copied().fold(f64::INFINITY, f64::min);
            return Some(PoolLimitState::Account { resets_at });
        }
        let usable: Vec<&Credential> = live
            .iter()
            .copied()
            .filter(|entry| !benched.contains_key(entry.id.as_str()))
            .collect();
        let mut cooled = std::collections::BTreeMap::new();
        for model in models {
            let waits: Vec<f64> = usable
                .iter()
                .filter_map(|entry| {
                    entry
                        .model_cooldown_until(Some(model), now)
                        .filter(|until| !entry.is_entitlement_bench(model, *until, now))
                })
                .collect();
            if !usable.is_empty()
                && waits.len() == usable.len()
                && let Some(until) = waits.into_iter().fold(None, |min: Option<f64>, value| {
                    Some(min.map_or(value, |m| m.min(value)))
                })
            {
                cooled.insert(model.clone(), until);
            }
        }
        (!cooled.is_empty()).then_some(PoolLimitState::Models { models: cooled })
    }

    pub fn entries(&self) -> &[Credential] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn find(&self, id: &str) -> Option<&Credential> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// The entry a request would use now, without counting or saving anything (`peek`).
    pub fn peek(&self, now: f64) -> Option<&Credential> {
        self.peek_for(now, None)
    }

    /// [`Pool::peek`] for a request carrying `model` (skips an active cooldown for that model).
    pub fn peek_for(&self, now: f64, model: Option<&str>) -> Option<&Credential> {
        let sole = self.sole_credential();
        self.entries.iter().find(|entry| {
            !entry.runtime_key().trim().is_empty()
                && entry.last_status.as_deref() != Some(STATUS_DEAD)
                && !entry.exhausted_until(sole).is_some_and(|until| now < until)
                && !entry
                    .model_cooldown_until(model, now)
                    .is_some_and(|until| now < until)
        })
    }

    fn sole_credential(&self) -> bool {
        self.sole_credential_count()
    }

    fn sole_credential_count(&self) -> bool {
        self.entries
            .iter()
            .filter(|entry| entry.last_status.as_deref() != Some(STATUS_DEAD))
            .count()
            <= 1
    }

    /// Every pool key `auth.json` holds entries for, sorted (profile rows plus root fallback
    /// rows when the profile is a named profile).
    pub fn stored_keys(profile_root: &Path) -> io::Result<Vec<String>> {
        let document = read_document(&auth_path(profile_root))?;
        let mut keys: Vec<String> = document
            .get("credential_pool")
            .and_then(Value::as_object)
            .map(|pools| pools.keys().cloned().collect())
            .unwrap_or_default();
        let profile_path = auth_path(profile_root);
        if let Some(root_path) = fork::root_auth_path(profile_root)
            && !fork::same_store(&profile_path, &root_path)
            && let Ok(root) = read_document(&root_path)
            && let Some(pools) = root.get("credential_pool").and_then(Value::as_object)
        {
            keys.extend(pools.keys().cloned());
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// Entries not in cooldown. Elapsed cooldowns are cleared and old manual dead entries pruned,
    /// and either change is saved.
    fn available(&mut self, now: f64, model: Option<&str>) -> io::Result<Vec<usize>> {
        let sole = self.sole_credential_count();
        let mut changed = false;
        let before = self.entries.len();
        self.entries.retain(|entry| {
            !(entry.last_status.as_deref() == Some(STATUS_DEAD)
                && entry.is_manual()
                && entry
                    .last_status_at
                    .is_some_and(|at| now - at > DEAD_MANUAL_PRUNE_TTL_SECONDS))
        });
        if self.entries.len() != before {
            eprintln!(
                "credential pool: pruned a dead {} credential; re-add it with `hermes auth add {}`",
                self.provider, self.provider
            );
            changed = true;
        }
        let mut available = Vec::new();
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if entry.runtime_key().trim().is_empty()
                || entry.last_status.as_deref() == Some(STATUS_DEAD)
            {
                continue;
            }
            if entry
                .model_cooldown_until(model, now)
                .is_some_and(|until| now < until)
            {
                continue;
            }
            if entry.last_status.as_deref() == Some(STATUS_EXHAUSTED) {
                if entry.exhausted_until(sole).is_some_and(|until| now < until) {
                    continue;
                }
                entry.clear_status();
                entry.last_status = Some(STATUS_OK.to_owned());
                changed = true;
            }
            available.push(index);
        }
        if changed {
            self.persist()?;
        }
        Ok(available)
    }

    /// Pick the next credential (`select`), counting the pick and saving the pool. `None` when
    /// every entry is in cooldown, dead or empty.
    pub fn select(&mut self, now: f64) -> io::Result<Option<Credential>> {
        self.select_for(now, None)
    }

    /// [`Pool::select`] scoped to a model: entries cooling down for `model` are skipped.
    pub fn select_for(&mut self, now: f64, model: Option<&str>) -> io::Result<Option<Credential>> {
        self.select_except(now, &[], model)
    }

    fn select_except(
        &mut self,
        now: f64,
        skip: &[String],
        model: Option<&str>,
    ) -> io::Result<Option<Credential>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        let available: Vec<usize> = self
            .available(now, model)?
            .into_iter()
            .filter(|index| !skip.contains(&self.entries[*index].id))
            .collect();
        if available.is_empty() {
            return Ok(None);
        }
        let picked = match self.strategy {
            Strategy::Random => {
                let roll = uuid::Uuid::new_v4().as_u128();
                available[usize::try_from(roll % available.len() as u128).unwrap_or(0)]
            }
            Strategy::LeastUsed if available.len() > 1 => *available
                .iter()
                .min_by_key(|index| self.entries[**index].request_count)
                .unwrap_or(&available[0]),
            _ => available[0],
        };
        self.entries[picked].request_count += 1;
        let chosen = self.entries[picked].clone();
        if self.strategy == Strategy::RoundRobin && available.len() > 1 {
            let entry = self.entries.remove(picked);
            self.entries.push(entry);
            for (priority, entry) in self.entries.iter_mut().enumerate() {
                entry.priority = i64::try_from(priority).unwrap_or(i64::MAX);
            }
        }
        self.persist()?;
        Ok(self.find(&chosen.id).cloned().or(Some(chosen)))
    }

    /// Mark the entry `id` exhausted (or dead) after `failure`, then pick another credential
    /// (`mark_exhausted_and_rotate`). Model-scoped failures (Anthropic per-model 429s, Codex
    /// account model entitlement, Nous usage-window 402) record a model cooldown on the entry
    /// and every key sibling instead of benching the whole credential. Other failures mark every
    /// entry sharing the failed key.
    pub fn mark_exhausted_and_rotate(
        &mut self,
        id: &str,
        failure: &Failure,
        now: f64,
    ) -> io::Result<Option<Credential>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        self.reload()?;
        let Some(failed_key) = self.find(id).map(|entry| entry.runtime_key().to_owned()) else {
            return self.select_except(now, &[id.to_owned()], failure.model.as_deref());
        };
        let model_scoped = failure.model.is_some()
            && if failure.failure_reason.is_some() {
                failure.model_scoped
            } else {
                self.provider == "anthropic" && failure.status == Some(429)
            };
        if model_scoped
            && let Some(model) = failure
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
        {
            self.cool_down_model(id, &failed_key, model, failure, now)?;
            return self.select_except(now, &[], Some(model));
        }
        let mut marked = Vec::new();
        for entry in &mut self.entries {
            if entry.id == id || (!failed_key.is_empty() && entry.runtime_key() == failed_key) {
                let dead = failure.dead || entry.last_status.as_deref() == Some(STATUS_DEAD);
                entry.last_status =
                    Some(if dead { STATUS_DEAD } else { STATUS_EXHAUSTED }.to_owned());
                entry.last_status_at = Some(now);
                entry.last_error_code = failure.status;
                entry.last_error_reason.clone_from(&failure.reason);
                entry.last_error_message.clone_from(&failure.message);
                entry.last_error_reset_at = failure.reset_at;
                if let Some(reason) = failure.failure_reason.as_deref().filter(|r| !r.is_empty()) {
                    entry.extra.insert(
                        "failure_reason".to_owned(),
                        Value::String(reason.to_owned()),
                    );
                } else {
                    entry.extra.remove("failure_reason");
                }
                marked.push(entry.id.clone());
            }
        }
        self.persist()?;
        self.select_except(now, &marked, failure.model.as_deref())
    }

    /// `_cool_down_model`: record a model-scoped cooldown on the failed entry and every sibling
    /// sharing its runtime key. Entitlement benches last until an explicit reset; rate/usage
    /// windows cap at 8/32 days and honor the provider's reset time when present.
    fn cool_down_model(
        &mut self,
        id: &str,
        failed_key: &str,
        model: &str,
        failure: &Failure,
        now: f64,
    ) -> io::Result<()> {
        let reason = failure.failure_reason.as_deref().unwrap_or("");
        let kind = if reason == FAILURE_REASON_MODEL_ENTITLEMENT {
            COOLDOWN_KIND_ENTITLEMENT
        } else {
            COOLDOWN_KIND_WINDOW
        };
        let sole = self.sole_credential();
        let until = if kind == COOLDOWN_KIND_ENTITLEMENT {
            now + 365.0 * 24.0 * 60.0 * 60.0
        } else {
            let cap = if reason == FAILURE_REASON_USAGE_WINDOW {
                32.0 * 24.0 * 60.0 * 60.0
            } else {
                8.0 * 24.0 * 60.0 * 60.0
            };
            let ttl = exhausted_ttl(Some(429), sole, false);
            let proposed = failure.reset_at.unwrap_or(now + ttl);
            proposed.min(now + cap)
        };
        for entry in &mut self.entries {
            if entry.id != id && (failed_key.is_empty() || entry.runtime_key() != failed_key) {
                continue;
            }
            let mut cooldowns = entry
                .extra
                .get("model_cooldowns")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let existing = cooldowns.get(model).and_then(Value::as_f64).unwrap_or(0.0);
            cooldowns.insert(model.to_owned(), Value::from(until.max(existing)));
            entry
                .extra
                .insert("model_cooldowns".to_owned(), Value::Object(cooldowns));
            let mut kinds = entry
                .extra
                .get("model_cooldown_kinds")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            kinds.insert(model.to_owned(), Value::String(kind.to_owned()));
            entry
                .extra
                .insert("model_cooldown_kinds".to_owned(), Value::Object(kinds));
        }
        self.persist()
    }

    /// Acquire a soft lease on the least-leased available credential (priority as tie-break).
    /// When every credential is at `max_concurrent`, still return the least-leased one instead
    /// of blocking. The returned guard releases the lease when dropped.
    pub fn acquire_lease(&mut self, now: f64) -> io::Result<Option<PoolLease>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        let available = self.available(now, None)?;
        if available.is_empty() {
            return Ok(None);
        }
        let below_cap: Vec<usize> = available
            .iter()
            .copied()
            .filter(|index| {
                lease::active_count(&self.path, &self.entries[*index].id) < self.max_concurrent
            })
            .collect();
        let pool = if below_cap.is_empty() {
            &available
        } else {
            &below_cap
        };
        let chosen = *pool
            .iter()
            .min_by_key(|index| {
                let entry = &self.entries[**index];
                (lease::active_count(&self.path, &entry.id), entry.priority)
            })
            .unwrap_or(&pool[0]);
        let entry = &self.entries[chosen];
        Ok(Some(lease::acquire(&self.path, &entry.id)))
    }

    /// Lease `credential_id` directly (upstream `acquire_lease(credential_id)`).
    pub fn acquire_lease_for(
        &mut self,
        credential_id: &str,
        now: f64,
    ) -> io::Result<Option<PoolLease>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        let _ = now;
        if self.find(credential_id).is_none() {
            return Ok(None);
        }
        Ok(Some(lease::acquire(&self.path, credential_id)))
    }

    /// Release one lease previously acquired for `credential_id`.
    pub fn release_lease(&self, credential_id: &str) {
        lease::release(&self.path, credential_id);
    }

    /// Active lease count for `credential_id` in this process.
    pub fn active_leases(&self, credential_id: &str) -> usize {
        lease::active_count(&self.path, credential_id)
    }

    /// Replace the stored entry with the same id (after a token refresh).
    pub fn update(&mut self, credential: &Credential) -> io::Result<()> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        self.reload()?;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.id == credential.id)
        {
            let count = entry.request_count.max(credential.request_count);
            *entry = credential.clone();
            entry.request_count = count;
            self.persist()?;
        }
        Ok(())
    }

    /// Append `credential` after the existing entries (`add_entry`).
    pub fn add(&mut self, mut credential: Credential) -> io::Result<Credential> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        if self.borrowed_single_use {
            // A profile `auth add` owns only the credential it adds; borrowed root rows stay in
            // root (never copied into the profile store).
            self.borrowed_single_use = false;
            self.borrowed_singleton = false;
            self.entries.clear();
            credential.priority = 0;
            self.entries.push(credential.clone());
            self.persist()?;
            return Ok(credential);
        }
        self.reload()?;
        credential.priority = self
            .entries
            .iter()
            .map(|entry| entry.priority)
            .max()
            .map_or(0, |max| max + 1);
        self.entries.push(credential.clone());
        self.persist()?;
        Ok(credential)
    }

    /// Resolve `target` to a 0-based index: an exact id, then a 1-based position, then a unique
    /// case-insensitive label (`resolve_target`).
    pub fn resolve_target(&self, target: &str) -> Result<usize, String> {
        let raw = target.trim();
        if raw.is_empty() {
            return Err("No credential target provided.".to_owned());
        }
        if let Some(index) = self.entries.iter().position(|entry| entry.id == raw) {
            return Ok(index);
        }
        let label_matches: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.label.trim().eq_ignore_ascii_case(raw))
            .map(|(index, _)| index)
            .collect();
        if raw.chars().all(|c| c.is_ascii_digit()) {
            let position: usize = raw.parse().unwrap_or(0);
            if (1..=self.entries.len()).contains(&position) {
                return Ok(position - 1);
            }
            if !label_matches.is_empty() {
                return Err(format!(
                    "No credential #{position}. A credential is labelled \"{raw}\"; a digit target always means the numbered position, so address it by entry id (see `hermes auth list`)."
                ));
            }
            return Err(format!("No credential #{position}."));
        }
        match label_matches.as_slice() {
            [index] => Ok(*index),
            [] => Err(format!("No credential matching \"{raw}\".")),
            _ => Err(format!(
                "Ambiguous credential label \"{raw}\". Use the numeric index or entry id instead."
            )),
        }
    }

    /// `move_entry`: place the entry `id` at a clamped zero-based position and persist
    /// contiguous priorities. `None` when no entry has that id.
    pub fn move_entry(&mut self, id: &str, priority: i64) -> io::Result<Option<Credential>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        self.reload()?;
        let Some(from) = self.entries.iter().position(|entry| entry.id == id) else {
            return Ok(None);
        };
        let moved = self.entries.remove(from);
        let at =
            usize::try_from(priority.max(0)).map_or(usize::MAX, |at| at.min(self.entries.len()));
        self.entries.insert(at, moved);
        for (position, entry) in self.entries.iter_mut().enumerate() {
            entry.priority = i64::try_from(position).unwrap_or(i64::MAX);
        }
        // Apply load-time ordering now so the reported position survives a reload.
        normalize_priorities(&self.provider, &mut self.entries);
        self.entries.sort_by_key(|entry| entry.priority);
        self.persist()?;
        Ok(self.entries.iter().find(|entry| entry.id == id).cloned())
    }

    /// Remove the entry at `index` and renumber priorities.
    pub fn remove_index(&mut self, index: usize) -> io::Result<Option<Credential>> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        self.reload()?;
        if index >= self.entries.len() {
            return Ok(None);
        }
        let removed = self.entries.remove(index);
        for (priority, entry) in self.entries.iter_mut().enumerate() {
            entry.priority = i64::try_from(priority).unwrap_or(i64::MAX);
        }
        self.persist()?;
        Ok(Some(removed))
    }

    /// Clear the error state of every entry, or of the one at `index`; the number cleared.
    pub fn reset_statuses(&mut self, index: Option<usize>) -> io::Result<usize> {
        let _lock = AuthStoreLock::acquire_path(&self.path).ok();
        self.reload()?;
        let mut count = 0;
        for (position, entry) in self.entries.iter_mut().enumerate() {
            if index.is_some_and(|wanted| wanted != position) {
                continue;
            }
            if entry.last_status.is_some()
                || entry.last_status_at.is_some()
                || entry.last_error_code.is_some()
                || entry.extra.contains_key("failure_reason")
            {
                count += 1;
            }
            entry.clear_status();
            entry.extra.remove("failure_reason");
        }
        self.persist()?;
        Ok(count)
    }
}

/// Why a credential failed.
#[derive(Clone, Debug, Default)]
pub struct Failure {
    pub status: Option<u16>,
    /// Provider error code/type (`last_error_reason`).
    pub reason: Option<String>,
    /// Normalized human-readable error text (`last_error_message`), already redacted.
    pub message: Option<String>,
    pub reset_at: Option<f64>,
    /// The grant is gone for good (a refused refresh token): never retry the entry.
    pub dead: bool,
    /// Classifier verdict persisted as `failure_reason` (billing/usage_window/model_entitlement/...).
    pub failure_reason: Option<String>,
    /// Requested model for model-scoped failures.
    pub model: Option<String>,
    /// Whether the classifier scoped this failure to `model` only.
    pub model_scoped: bool,
}

mod binding;
mod classifier;
mod fork;
mod lease;
mod seeding;
pub use binding::{Binding, rotates_on};
pub use classifier::{
    ErrorClassificationHook, ErrorContext, FAILURE_REASON_AUTH, FAILURE_REASON_BILLING,
    FAILURE_REASON_BILLING_UNVERIFIED, FAILURE_REASON_MODEL_ENTITLEMENT,
    FAILURE_REASON_USAGE_WINDOW, classify_failure, classify_failure_with_hook,
    normalize_error_context, redact_error_text, should_rotate_reason,
};
pub use fork::heal_forked_single_use_grants;
pub use lease::{DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL, PoolLease};

#[cfg(test)]
mod tests;
