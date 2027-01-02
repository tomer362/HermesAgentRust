//! Guest Nous identity minting and portal `managed_tools` entitlement probing.
//!
//! Mirrors the bounded synchronous half of upstream `hermes_cli/anon_auth.py`
//! (`ensure_portal_identity` / `_mint_locked` / `exchange_anon_jwt` / `apply_exchange_to_state`),
//! `hermes_cli/nous_account.py` (`managed_tools_rolled_out`) and
//! `tools/connectors/gateway/config.py` (`ensure_guest_identity` / `guest_identity_pending`).
//!
//! All network and auth-store seams are injectable: tests drive the portal create/exchange/account
//! probes through [`crate::hosted_connectors::PortalTransport`] and a fixed clock without I/O
//! beyond the temp profile's `auth.json` and the root's `shared/nous_auth.json` store. The shared
//! cross-profile store is adopted/reconciled under a cross-process lock file and dead guests are
//! retired (`clear_dead_guest`). Browser challenges (`428 challenge_required`) are parsed and
//! worked through [`crate::guest_challenge`] with an injectable presenter/clock/sleeper seam:
//! poll `/api/anonymous/challenge/status`, re-mint once, then surface the pending refusal; a
//! `pow_` response remains the separate proof-of-work refusal (the portal page owns that check).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::guest_challenge::{
    BrowserChallenge, CHALLENGE_WAIT_SECONDS, ChallengeOptions, ChallengeSurface, clear_pending,
    gave_up_recently, give_up, host_outcome, parse_browser_challenge, record_challenge,
};
use crate::hosted_connectors::{
    PortalHttpRequest, PortalHttpResponse, PortalTransport, ReqwestPortalTransport,
    profile_for_auth,
};
use crate::media;

pub const ANON_AUTH_METHOD: &str = "anonymous";
pub const ANON_CLIENT_ID: &str = "nas-anonymous";
pub const ANON_ACCOUNT_TIER: &str = "anonymous";
pub const ANON_SECRET_ENV: &str = "HERMES_ANON_API_SECRET";
pub const PREVIEW_FULL_CONNECTORS_ENV: &str = "HERMES_PREVIEW_FULL_CONNECTORS";
pub const SETUP_FAILED: &str = "Hosted connectors could not be set up. ";
const DEFAULT_NOUS_WELCOME_URL: &str = "https://welcome-api.nousresearch.com/v1";
const GUEST_MINT_TIMEOUT_SECONDS: u64 = 5;
const ACCOUNT_PROBE_TIMEOUT_SECONDS: u64 = 8;
const MIN_JWT_TTL_SECONDS: f64 = 60.0;
const MINT_RETRY_LADDER: [f64; 3] = [15.0, 60.0, 300.0];
const MINT_PAUSED_MIN_WAIT: f64 = 60.0;

pub const ANON_GATE_CLOSED: &str = "anon_gate_closed";
pub const ANON_GATE_PAUSED: &str = "anon_gate_paused";
pub const ANON_RATE_LIMITED: &str = "anon_rate_limited";
pub const ANON_POW_REQUIRED: &str = "anon_pow_required";
pub const ANON_CREDENTIAL_DEAD: &str = "anon_credential_dead";
pub const ANON_UNREACHABLE: &str = "anon_unreachable";
pub const ANON_SERVER_ERROR: &str = "anon_server_error";
pub const ANON_CHALLENGE_REQUIRED: &str = "anon_challenge_required";
pub const ANON_SIGNIN_REQUIRED: &str = "anon_signin_required";
pub const ANON_ACCOUNT_LOCKED: &str = "anon_account_locked";

fn terminal(code: &str) -> bool {
    matches!(
        code,
        ANON_GATE_CLOSED | ANON_POW_REQUIRED | ANON_ACCOUNT_LOCKED | ANON_SIGNIN_REQUIRED
    )
}

/// A rounded, spoken duration for user copy (`anon_auth.friendly_wait`).
pub fn friendly_wait(seconds: f64) -> String {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    if seconds <= 15.0 {
        "a few seconds".to_owned()
    } else if seconds < 90.0 {
        "about a minute".to_owned()
    } else if seconds < 3600.0 {
        format!("about {} minutes", (seconds / 60.0).round() as i64)
    } else {
        let hours = (seconds / 3600.0).round() as i64;
        if hours <= 1 {
            "about an hour".to_owned()
        } else {
            format!("about {hours} hours")
        }
    }
}

/// The surface-agnostic sentence for a free-tier failure code (`anon_failure_copy`).
pub fn anon_failure_copy(code: &str, retry_after: Option<f64>) -> String {
    let wait = friendly_wait(retry_after.filter(|value| *value > 0.0).unwrap_or(60.0));
    match code {
        ANON_GATE_CLOSED => "This version can't be used without a Nous account. Signing in is free.".to_owned(),
        ANON_GATE_PAUSED => "Using Hermes without signing in is paused for a moment. Signing in is free.".to_owned(),
        ANON_RATE_LIMITED => format!(
            "Lots of people are getting started right now. Try again in {wait}. Signing in is free and skips the wait."
        ),
        ANON_POW_REQUIRED => "The Nous server asked for a proof of work, but that isn't implemented in your Agent yet. Sign in with a Nous account to continue.".to_owned(),
        ANON_CHALLENGE_REQUIRED => "Finish the quick check in your browser, then try again.".to_owned(),
        ANON_SIGNIN_REQUIRED => "Free guest access isn't available here. Sign in with a Nous account to continue.".to_owned(),
        ANON_ACCOUNT_LOCKED => "This session can't continue without signing in. Signing in is free.".to_owned(),
        ANON_CREDENTIAL_DEAD => "Your session ended. A new one starts on its own.".to_owned(),
        ANON_UNREACHABLE => "The Nous service couldn't be reached. Check your internet connection and try again.".to_owned(),
        _ => "The Nous service had a hiccup. Try again in a moment.".to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GuestMintError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after: f64,
    /// A parsed browser challenge the caller may work before retrying the exchange.
    pub challenge: Option<Box<BrowserChallenge>>,
}

impl std::fmt::Display for GuestMintError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// The model-facing copy for a failed guest setup (`ensure_guest_identity`).
pub fn setup_failure_copy(error: &GuestMintError) -> String {
    format!("{SETUP_FAILED}{}", error.message)
}

#[derive(Clone, Debug)]
struct MintFailure {
    code: String,
    retryable: bool,
    retry_after: f64,
    not_before: f64,
    attempts: usize,
}

impl MintFailure {
    fn as_error(&self) -> GuestMintError {
        GuestMintError {
            code: self.code.clone(),
            message: anon_failure_copy(&self.code, Some(self.retry_after)),
            retryable: self.retryable,
            retry_after: self.retry_after,
            challenge: None,
        }
    }
}

fn challenge_required_error(challenge: BrowserChallenge) -> GuestMintError {
    GuestMintError {
        code: ANON_CHALLENGE_REQUIRED.to_owned(),
        message: anon_failure_copy(ANON_CHALLENGE_REQUIRED, None),
        retryable: true,
        retry_after: 0.0,
        challenge: Some(Box::new(challenge)),
    }
}

fn still_pending_error(host_hint: bool) -> GuestMintError {
    let message = if host_hint {
        "The quick check couldn't finish. Try again.".to_owned()
    } else {
        anon_failure_copy(ANON_CHALLENGE_REQUIRED, None)
    };
    GuestMintError {
        code: ANON_CHALLENGE_REQUIRED.to_owned(),
        message,
        retryable: true,
        retry_after: 0.0,
        challenge: None,
    }
}

static MINT_FAILURES: LazyLock<Mutex<HashMap<PathBuf, MintFailure>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn memo_key(profile: &Path) -> PathBuf {
    std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf())
}

fn failure_for(profile: &Path) -> Option<MintFailure> {
    MINT_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&memo_key(profile))
        .cloned()
}

fn note_failure(
    profile: &Path,
    code: &str,
    retry_after_hint: Option<f64>,
    now: f64,
) -> GuestMintError {
    let key = memo_key(profile);
    let mut failures = MINT_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = failures.get(&key).cloned();
    let attempts = previous
        .as_ref()
        .filter(|failure| failure.code == code)
        .map_or(1, |failure| failure.attempts + 1);
    let retryable = !terminal(code);
    let (retry_after, not_before) = if retryable {
        let mut wait = retry_after_hint
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or_else(|| MINT_RETRY_LADDER[(attempts.min(3)) - 1]);
        if code == ANON_GATE_PAUSED {
            wait = wait.max(MINT_PAUSED_MIN_WAIT);
        }
        let wait = wait.max(1.0);
        (wait, now + wait)
    } else {
        (0.0, f64::INFINITY)
    };
    let failure = MintFailure {
        code: code.to_owned(),
        retryable,
        retry_after,
        not_before,
        attempts,
    };
    let error = failure.as_error();
    failures.insert(key, failure);
    error
}

fn clear_failure(profile: &Path) {
    MINT_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&memo_key(profile));
}

/// Drop the in-process guest mint failure memo (tests / embedders).
pub fn reset_guest_mint_memo() {
    MINT_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

pub fn now_epoch() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// `nous.guest` (default true) — guests may be created for this profile.
pub fn guest_allowed(profile: &Path) -> bool {
    crate::web::managed::guest_allowed(Some(profile))
}

/// The raw stored `providers.nous` state, even when guests are switched off.
pub fn raw_nous_state(profile: &Path) -> Option<Value> {
    crate::hosted_connectors::portal_state(profile)
}

pub fn is_guest_state(state: &Value) -> bool {
    state.get("auth_method").and_then(Value::as_str) == Some(ANON_AUTH_METHOD)
}

fn state_token(state: &Value) -> Option<String> {
    let primary = state
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty());
    if let Some(token) = primary {
        return Some(token.to_owned());
    }
    if !is_guest_state(state) {
        return None;
    }
    state
        .get("connectors_token")
        .and_then(|token| token.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// `guest_identity_pending`: no Nous identity or bearer yet, and a guest one may be created
/// (`nous.guest` is not false and no earlier mint was refused for good).
pub fn guest_identity_pending(profile: &Path) -> bool {
    guest_identity_pending_with(profile, now_epoch())
}

pub fn guest_identity_pending_with(profile: &Path, _now: f64) -> bool {
    if !guest_allowed(profile) {
        return false;
    }
    if raw_nous_state(profile).is_some() {
        return false;
    }
    if media::profile_env(profile, "TOOL_GATEWAY_USER_TOKEN").is_some() {
        return false;
    }
    match failure_for(profile) {
        None => true,
        Some(failure) => failure.retryable,
    }
}

/// The last failed guest creation for this profile, worded with the wait still left.
pub fn guest_setup_failure(profile: &Path) -> Option<String> {
    failure_for(profile).map(|failure| {
        format!(
            "{SETUP_FAILED}{}",
            anon_failure_copy(&failure.code, Some(failure.retry_after))
        )
    })
}

fn auth_store_path(profile: &Path) -> PathBuf {
    profile_for_auth(profile).join("auth.json")
}

fn load_auth_store(profile: &Path) -> Value {
    let path = auth_store_path(profile);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            serde_json::from_str::<Value>(text).ok()
        })
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn save_nous_state(profile: &Path, state: &Value) -> Result<(), String> {
    let mut store = load_auth_store(profile);
    let object = store
        .as_object_mut()
        .ok_or_else(|| "auth store must be a JSON object".to_owned())?;
    let providers = object
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(Map::new());
    }
    if let Some(providers) = providers.as_object_mut() {
        providers.insert("nous".to_owned(), state.clone());
    }
    let path = auth_store_path(profile);
    crate::profile_store::write_private_json(&path, &store).map_err(|error| error.to_string())
}

fn save_adopted_nous_state(profile: &Path, state: &Value) -> Result<(), String> {
    let mut store = load_auth_store(profile);
    let object = store
        .as_object_mut()
        .ok_or_else(|| "auth store must be a JSON object".to_owned())?;
    let providers = object
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(Map::new());
    }
    if let Some(providers) = providers.as_object_mut() {
        providers.insert("nous".to_owned(), state.clone());
    }
    if !is_guest_state(state) {
        object.insert("active_provider".to_owned(), json!("nous"));
    }
    let path = auth_store_path(profile);
    crate::profile_store::write_private_json(&path, &store).map_err(|error| error.to_string())
}

/// Directory of the shared Nous token store: `HERMES_SHARED_AUTH_DIR` or `<root>/shared/`
/// (`hermes_cli/auth_nous.py::_nous_shared_auth_dir`).
fn shared_auth_dir(profile: &Path) -> PathBuf {
    if let Some(override_dir) = media::profile_env(profile, "HERMES_SHARED_AUTH_DIR")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(override_dir);
    }
    let root = crate::hosted_connectors::launch_root(profile).unwrap_or(profile);
    root.join("shared")
}

fn shared_store_path(profile: &Path) -> PathBuf {
    shared_auth_dir(profile).join("nous_auth.json")
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn read_shared_nous_state(profile: &Path) -> Option<Value> {
    let path = shared_store_path(profile);
    let text = std::fs::read_to_string(&path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let payload: Value = serde_json::from_str(text).ok()?;
    let object = payload.as_object()?;
    let has_tokens = nonempty_string(object.get("anon_token")).is_some()
        || (nonempty_string(object.get("access_token")).is_some()
            && nonempty_string(object.get("refresh_token")).is_some());
    has_tokens.then_some(payload)
}

fn shared_identity_key(state: Option<&Value>) -> Option<String> {
    let state = state?;
    if is_guest_state(state) {
        nonempty_string(state.get("anon_token")).map(str::to_owned)
    } else {
        nonempty_string(state.get("refresh_token")).map(str::to_owned)
    }
}

fn shared_shape(state: &Value) -> Map<String, Value> {
    let mut shape = Map::new();
    for key in [
        "access_token",
        "refresh_token",
        "token_type",
        "scope",
        "client_id",
        "portal_base_url",
        "inference_base_url",
        "obtained_at",
        "expires_at",
    ] {
        if let Some(value) = state.get(key).filter(|value| !value.is_null()) {
            shape.insert(key.to_owned(), value.clone());
        }
    }
    if !shape.contains_key("token_type") {
        shape.insert("token_type".to_owned(), json!("Bearer"));
    }
    if !shape.contains_key("portal_base_url") {
        shape.insert(
            "portal_base_url".to_owned(),
            json!("https://portal.nousresearch.com"),
        );
    }
    if !shape.contains_key("inference_base_url") {
        let default_url = if is_guest_state(state) {
            DEFAULT_NOUS_WELCOME_URL
        } else {
            "https://inference-api.nousresearch.com/v1"
        };
        shape.insert("inference_base_url".to_owned(), json!(default_url));
    }
    for key in [
        "grant_obtained_at",
        "refresh_expires_at",
        "auth_method",
        "account_tier",
        "anon_token",
        "user_id",
        "org_id",
        "connectors_token",
        "welcome_claim",
    ] {
        if let Some(value) = state
            .get(key)
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        {
            shape.insert(key.to_owned(), value.clone());
        }
    }
    shape
}

/// Cross-process lock for the shared Nous store (`<shared>/nous_auth.lock`, matching upstream
/// `_nous_shared_store_lock`'s `with_suffix(".lock")`). Lock files are opened create-if-missing;
/// a failure to create/open the lock falls back to the unlocked path (best-effort, never blocks
/// a guest mint on a read-only shared directory).
fn with_shared_store_lock<T>(profile: &Path, action: impl FnOnce() -> T) -> T {
    let path = shared_store_path(profile).with_extension("lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(_guard) = hermes_config::file_lock::FileLock::acquire(&path) else {
        return action();
    };
    action()
}

fn write_shared_nous_state_locked(profile: &Path, state: &Value, renewal: bool) {
    let shareable = nonempty_string(state.get("anon_token")).is_some()
        || (nonempty_string(state.get("refresh_token")).is_some()
            && nonempty_string(state.get("access_token")).is_some());
    if !shareable {
        return;
    }
    let mut shared = Map::new();
    shared.insert("_schema".to_owned(), json!(1));
    shared.extend(shared_shape(state));
    shared.insert("updated_at".to_owned(), json!(iso_at(now_epoch())));
    let held = read_shared_nous_state(profile);
    let same =
        held.is_some() && shared_identity_key(held.as_ref()) == shared_identity_key(Some(state));
    if renewal
        && let Some(held) = held.as_ref().and_then(Value::as_object)
        && !same
    {
        let mut merged = held.clone();
        merged.insert("renewal".to_owned(), Value::Object(shared));
        let _ = crate::profile_store::write_private_json(
            &shared_store_path(profile),
            &Value::Object(merged),
        );
        return;
    }
    if same && let Some(renewal_value) = held.as_ref().and_then(|held| held.get("renewal")) {
        shared.insert("renewal".to_owned(), renewal_value.clone());
    }
    let _ = crate::profile_store::write_private_json(
        &shared_store_path(profile),
        &Value::Object(shared),
    );
}

fn write_shared_nous_state(profile: &Path, state: &Value, renewal: bool) {
    with_shared_store_lock(profile, || {
        write_shared_nous_state_locked(profile, state, renewal)
    });
}

/// Adopt the shared store's identity when it differs from this profile's and the profile
/// is not keeping an account over a shared guest (`_reconcile_and_provision`), or seed the
/// shared store from the profile's existing identity when it is empty.
fn reconcile_shared_identity(profile: &Path) -> Option<Value> {
    with_shared_store_lock(profile, || {
        let profile_state = raw_nous_state(profile);
        let shared = read_shared_nous_state(profile);
        let account_kept = profile_state
            .as_ref()
            .is_some_and(|state| !is_guest_state(state))
            && shared.as_ref().is_some_and(is_guest_state);
        if shared.is_some()
            && !account_kept
            && shared_identity_key(shared.as_ref()) != shared_identity_key(profile_state.as_ref())
        {
            let mut adopted = shared.clone().unwrap_or_else(|| json!({}));
            if let Some(object) = adopted.as_object_mut() {
                object.remove("renewal");
            }
            if save_adopted_nous_state(profile, &adopted).is_ok() {
                return Some(adopted);
            }
        }
        if let Some(state) = profile_state {
            if shared.is_none() {
                write_shared_nous_state_locked(profile, &state, false);
            }
            return Some(state);
        }
        None
    })
}

/// Retire a dead guest so the next need re-mints (`anon_auth.clear_dead_guest`). Only the
/// identity that actually failed is removed from the shared store; a profile's non-guest
/// account is never removed, and the mint failure memo is cleared.
pub fn clear_dead_guest(profile: &Path, _reason: &str, dead_token: Option<&str>) {
    with_shared_store_lock(profile, || clear_dead_guest_locked(profile, dead_token));
    clear_failure(profile);
}

fn clear_dead_guest_locked(profile: &Path, dead_token: Option<&str>) {
    let path = auth_store_path(profile);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Ok(mut store) = serde_json::from_str::<Value>(text)
            && store.is_object()
        {
            let mut token = dead_token.map(str::to_owned);
            let mut changed = false;
            if let Some(state) = store
                .get("providers")
                .and_then(|providers| providers.get("nous"))
                .filter(|state| is_guest_state(state))
            {
                let current = nonempty_string(state.get("anon_token")).map(str::to_owned);
                let remove = match (current.as_deref(), dead_token) {
                    (Some(current), Some(dead)) => current == dead,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if remove {
                    token = current;
                    if let Some(object) = store.as_object_mut() {
                        if let Some(providers) =
                            object.get_mut("providers").and_then(Value::as_object_mut)
                        {
                            providers.remove("nous");
                        }
                        if let Some(pool) = object
                            .get_mut("credential_pool")
                            .and_then(Value::as_object_mut)
                        {
                            pool.remove("nous");
                        }
                        if object.get("active_provider").and_then(Value::as_str) == Some("nous") {
                            object.insert("active_provider".to_owned(), Value::Null);
                        }
                    }
                    changed = true;
                }
            }
            if changed {
                let _ = crate::profile_store::write_private_json(&path, &store);
            }
            let shared = read_shared_nous_state(profile);
            let clear_shared = match (
                token.as_deref(),
                shared.as_ref().filter(|state| is_guest_state(state)),
            ) {
                (Some(token), Some(shared)) => {
                    nonempty_string(shared.get("anon_token")) == Some(token)
                }
                _ => false,
            };
            if clear_shared {
                let _ = std::fs::remove_file(shared_store_path(profile));
            }
        }
    } else if let Some(token) = dead_token {
        let shared = read_shared_nous_state(profile);
        if shared.as_ref().is_some_and(|state| {
            is_guest_state(state) && nonempty_string(state.get("anon_token")) == Some(token)
        }) {
            let _ = std::fs::remove_file(shared_store_path(profile));
        }
    }
}

fn header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn parse_retry_after(headers: &BTreeMap<String, String>) -> Option<f64> {
    header(headers, "retry-after")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn anon_headers(profile: &Path) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert(
        "user-agent".to_owned(),
        format!(
            "hermes-agent/{} (cli; {}; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
    if let Some(secret) = media::profile_env(profile, ANON_SECRET_ENV) {
        headers.insert("x-anonymous-api-secret".to_owned(), secret);
    }
    headers
}

fn mint_request_body(profile: &Path) -> Value {
    match media::profile_env(profile, PREVIEW_FULL_CONNECTORS_ENV).as_deref() {
        Some("1" | "true") => json!({"preview_full_connectors": true}),
        Some("0" | "false") => json!({"preview_full_connectors": false}),
        _ => json!({}),
    }
}

fn client_info() -> Value {
    json!({
        "name": "hermes-agent",
        "version": env!("CARGO_PKG_VERSION"),
        "surface": "cli",
        "platform": std::env::consts::OS,
        "capabilities": ["browser-v1"],
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnonAction {
    Create,
    Token,
}

fn classify_failure(action: AnonAction, response: &PortalHttpResponse) -> (String, Option<f64>) {
    let error = response
        .body
        .as_object()
        .and_then(|object| object.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let normalized = if error.starts_with("pow_") {
        "pow_".to_owned()
    } else {
        error
    };
    let status = response.status;
    let retry_after = parse_retry_after(&response.headers);
    if action == AnonAction::Token {
        match (status, normalized.as_str()) {
            (428, "challenge_required") => {
                return (ANON_CHALLENGE_REQUIRED.to_owned(), retry_after);
            }
            (428, "pow_") => return (ANON_POW_REQUIRED.to_owned(), retry_after),
            (428, _) => return (ANON_SIGNIN_REQUIRED.to_owned(), retry_after),
            (403, "signin_required" | "access_denied") => {
                return (ANON_SIGNIN_REQUIRED.to_owned(), retry_after);
            }
            _ => {}
        }
    }
    let code = match (status, normalized.as_str()) {
        (404, "unknown_token") => ANON_CREDENTIAL_DEAD,
        (404, _) => ANON_GATE_CLOSED,
        (401, "invalid_shared_secret") => ANON_GATE_CLOSED,
        (401, _) => ANON_CREDENTIAL_DEAD,
        (403, "account_locked") => ANON_ACCOUNT_LOCKED,
        (403, "anonymous_accounts_disabled" | "circuit_open") => ANON_GATE_PAUSED,
        (428, _) => ANON_POW_REQUIRED,
        (429, _) => ANON_RATE_LIMITED,
        (503, "temporarily_disabled") => ANON_GATE_PAUSED,
        (_, "pow_") => ANON_POW_REQUIRED,
        _ => ANON_SERVER_ERROR,
    };
    (code.to_owned(), retry_after)
}

fn anon_send(
    portal_origin: &str,
    path: &str,
    profile: &Path,
    body: Value,
    transport: &dyn PortalTransport,
) -> Result<PortalHttpResponse, String> {
    transport.send(&PortalHttpRequest {
        method: "POST".to_owned(),
        url: format!("{}{path}", portal_origin.trim_end_matches('/')),
        headers: anon_headers(profile),
        body: Some(body),
        timeout_seconds: GUEST_MINT_TIMEOUT_SECONDS,
    })
}

fn failure_from_response(
    action: AnonAction,
    profile: &Path,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    response: &PortalHttpResponse,
) -> Option<(String, Option<f64>)> {
    if matches!(response.status, 200 | 201) {
        return None;
    }
    let _ = (profile, portal_origin, transport);
    Some(classify_failure(action, response))
}

fn mint_guest(
    profile: &Path,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    now: f64,
) -> Result<Value, GuestMintError> {
    let response = anon_send(
        portal_origin,
        "/api/anonymous/create",
        profile,
        mint_request_body(profile),
        transport,
    )
    .map_err(|_| note_failure(profile, ANON_UNREACHABLE, None, now))?;
    if let Some((code, hint)) = failure_from_response(
        AnonAction::Create,
        profile,
        portal_origin,
        transport,
        &response,
    ) {
        return Err(note_failure(profile, &code, hint, now));
    }
    let token = response
        .body
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !token.starts_with("anon_") {
        return Err(note_failure(profile, ANON_SERVER_ERROR, None, now));
    }
    Ok(response.body)
}

fn decode_claims(token: &str) -> Option<Value> {
    let payload = token.trim().split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine.decode(payload.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.is_object().then_some(value)
}

fn scope_values(raw: Option<&Value>) -> Vec<String> {
    let mut scopes = Vec::new();
    match raw {
        Some(Value::String(text)) => {
            for part in text.replace(',', " ").split_whitespace() {
                if !part.is_empty() {
                    scopes.push(part.to_owned());
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    for part in text.replace(',', " ").split_whitespace() {
                        if !part.is_empty() {
                            scopes.push(part.to_owned());
                        }
                    }
                }
            }
        }
        _ => {}
    }
    scopes
}

fn is_connectors_only(token: &str) -> bool {
    let Some(claims) = decode_claims(token) else {
        return false;
    };
    let mut scopes = scope_values(claims.get("scope"));
    scopes.extend(scope_values(claims.get("scp")));
    !scopes.is_empty() && !scopes.iter().any(|scope| scope == "inference:invoke")
}

fn iso_at(epoch_seconds: f64) -> String {
    let seconds = epoch_seconds.floor() as i64;
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap())
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn validated_welcome_url(candidate: Option<&Value>) -> String {
    let Some(candidate) = candidate.and_then(Value::as_str) else {
        return DEFAULT_NOUS_WELCOME_URL.to_owned();
    };
    let candidate = candidate.trim().trim_end_matches('/');
    reqwest::Url::parse(candidate)
        .ok()
        .filter(|url| matches!(url.scheme(), "https" | "http") && url.host_str().is_some())
        .map(|_| candidate.to_owned())
        .unwrap_or_else(|| DEFAULT_NOUS_WELCOME_URL.to_owned())
}

fn apply_exchange_to_state(state: &mut Map<String, Value>, exchanged: &Value, now: f64) {
    let Some(access_token) = exchanged
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return;
    };
    let claims = decode_claims(access_token);
    let deadline = claims
        .as_ref()
        .and_then(|claims| claims.get("exp"))
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            now + exchanged
                .get("expires_in")
                .and_then(Value::as_f64)
                .unwrap_or(900.0)
        });
    if is_connectors_only(access_token) {
        state.insert(
            "connectors_token".to_owned(),
            json!({"access_token": access_token, "expires_at": iso_at(deadline)}),
        );
        return;
    }
    state.insert("access_token".to_owned(), json!(access_token));
    state.insert("token_type".to_owned(), json!("Bearer"));
    let scope = claims
        .as_ref()
        .and_then(|claims| claims.get("scope").or_else(|| claims.get("scp")))
        .map(|scope| match scope {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        })
        .filter(|scope| !scope.is_empty())
        .or_else(|| {
            state
                .get("scope")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    if let Some(scope) = scope {
        state.insert("scope".to_owned(), json!(scope));
    }
    state.insert("obtained_at".to_owned(), json!(iso_at(now)));
    state.insert("expires_at".to_owned(), json!(iso_at(deadline)));
    state.insert(
        "expires_in".to_owned(),
        json!((deadline - now).max(0.0).round() as i64),
    );
    let tier = claims
        .as_ref()
        .and_then(|claims| claims.get("account_tier"))
        .and_then(Value::as_str)
        .unwrap_or(ANON_ACCOUNT_TIER);
    state.insert("account_tier".to_owned(), json!(tier));
    state.insert(
        "inference_base_url".to_owned(),
        json!(validated_welcome_url(exchanged.get("inference_base_url"))),
    );
    for key in ["user_id", "org_id"] {
        if let Some(value) = exchanged.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            state.insert(key.to_owned(), json!(value));
        }
    }
    state.remove("refresh_token");
}

fn exchange_and_save(
    profile: &Path,
    existing: &Map<String, Value>,
    anon_token: &str,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    now: f64,
) -> Result<(), GuestMintError> {
    let response = anon_send(
        portal_origin,
        "/api/anonymous/token",
        profile,
        json!({"token": anon_token, "client": client_info(), "purpose": "connectors"}),
        transport,
    )
    .map_err(|_| note_failure(profile, ANON_UNREACHABLE, None, now))?;
    if response.status == 428
        && response.body.get("error").and_then(Value::as_str) == Some("challenge_required")
        && let Some(challenge) = parse_browser_challenge(&response.body, portal_origin)
    {
        return Err(challenge_required_error(challenge));
    }
    if let Some((code, hint)) = failure_from_response(
        AnonAction::Token,
        profile,
        portal_origin,
        transport,
        &response,
    ) {
        return Err(note_failure(profile, &code, hint, now));
    }
    if response
        .body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .is_none()
    {
        return Err(note_failure(profile, ANON_SERVER_ERROR, None, now));
    }
    let mut state = existing.clone();
    apply_exchange_to_state(&mut state, &response.body, now);
    let state_value = Value::Object(state);
    save_nous_state(profile, &state_value)
        .map_err(|_| note_failure(profile, ANON_SERVER_ERROR, None, now))?;
    write_shared_nous_state(profile, &state_value, false);
    clear_failure(profile);
    Ok(())
}

fn poll_challenge_status(
    profile: &Path,
    portal_origin: &str,
    anon_token: &str,
    transport: &dyn PortalTransport,
) -> String {
    let Ok(response) = anon_send(
        portal_origin,
        "/api/anonymous/challenge/status",
        profile,
        json!({"token": anon_token}),
        transport,
    ) else {
        return "pending".to_owned();
    };
    if (400..500).contains(&response.status) && response.status != 429 {
        // The service will not answer this poll (credential reaped, surface off): waiting
        // cannot change that; the exchange that follows is the authority.
        return "none".to_owned();
    }
    if response.status == 200
        && let Some(status) = response.body.get("status").and_then(Value::as_str)
    {
        return status.to_owned();
    }
    "pending".to_owned()
}

fn challenge_waiting(status: &str) -> bool {
    matches!(status, "pending" | "needs_interaction")
}

fn present_challenge(options: &ChallengeOptions, challenge: &BrowserChallenge) {
    if options.surface == ChallengeSurface::Desktop
        || (challenge.required
            && !options.background
            && options.surface != ChallengeSurface::Gateway)
    {
        (options.presenter).present(challenge);
    }
}

fn wait_for_challenge(
    profile: &Path,
    challenge: &BrowserChallenge,
    anon_token: &str,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    options: &ChallengeOptions,
) -> bool {
    if gave_up_recently(profile, options.now()) {
        return false;
    }
    let deadline = options.now() + CHALLENGE_WAIT_SECONDS.min(challenge.expires_in);
    // Poll first under the trust the credential was minted with: a caller queued behind another
    // finds the ticket already settled and returns without presenting anything.
    if !challenge_waiting(&poll_challenge_status(
        profile,
        portal_origin,
        anon_token,
        transport,
    )) {
        return true;
    }
    let recorded = record_challenge(profile, challenge, true, options.now());
    present_challenge(options, &recorded);
    let mut iterations = 0usize;
    while options.now() < deadline {
        if host_outcome(profile, &recorded, options.now()).is_some() {
            return true;
        }
        options.sleep(recorded.interval);
        let status = poll_challenge_status(profile, portal_origin, anon_token, transport);
        if !challenge_waiting(&status) {
            return true;
        }
        iterations += 1;
        if iterations > 100_000 {
            break;
        }
    }
    give_up(profile, options.now(), options.gave_up_cooldown);
    false
}

#[derive(Clone, Copy)]
struct ExchangeContext<'a> {
    profile: &'a Path,
    existing: &'a Map<String, Value>,
    anon_token: &'a str,
    portal_origin: &'a str,
    transport: &'a dyn PortalTransport,
    now: f64,
    options: &'a ChallengeOptions,
}

fn exchange_and_retry(
    context: &ExchangeContext<'_>,
    first: GuestMintError,
) -> Result<(), GuestMintError> {
    let ExchangeContext {
        profile,
        existing,
        anon_token,
        portal_origin,
        transport,
        now,
        options,
    } = *context;
    let Some(challenge) = first.challenge.as_deref().cloned() else {
        return Err(first);
    };
    if options.background || options.surface == ChallengeSurface::Gateway {
        // A background reader or a messaging gateway has nobody to wait on a check: publish the
        // challenge for a desktop client and return the retryable pending refusal immediately.
        let recorded = record_challenge(profile, &challenge, false, options.now());
        present_challenge(options, &recorded);
        return Err(still_pending_error(false));
    }
    let _result_arrived = wait_for_challenge(
        profile,
        &challenge,
        anon_token,
        portal_origin,
        transport,
        options,
    );
    match exchange_and_save(profile, existing, anon_token, portal_origin, transport, now) {
        Ok(()) => {
            clear_pending(profile);
            Ok(())
        }
        Err(error) if error.code == ANON_CHALLENGE_REQUIRED => {
            let again = error.challenge.as_deref().unwrap_or(&challenge);
            let recorded = record_challenge(profile, again, false, options.now());
            give_up(profile, options.now(), options.gave_up_cooldown);
            let host_hint = host_outcome(profile, &recorded, options.now()).is_some();
            Err(still_pending_error(host_hint))
        }
        Err(error) => {
            if !error.retryable {
                clear_pending(profile);
            }
            Err(error)
        }
    }
}

fn exchange_with_challenge(
    profile: &Path,
    existing: &Map<String, Value>,
    anon_token: &str,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    now: f64,
    options: &ChallengeOptions,
) -> Result<(), GuestMintError> {
    match exchange_and_save(profile, existing, anon_token, portal_origin, transport, now) {
        Ok(()) => {
            clear_pending(profile);
            Ok(())
        }
        Err(error) if error.code == ANON_CHALLENGE_REQUIRED && error.challenge.is_some() => {
            let context = ExchangeContext {
                profile,
                existing,
                anon_token,
                portal_origin,
                transport,
                now,
                options,
            };
            exchange_and_retry(&context, error)
        }
        Err(error) => {
            if !error.retryable {
                clear_pending(profile);
            }
            Err(error)
        }
    }
}

/// Create the guest identity on the first hosted connector action, synchronously, over an
/// injectable transport and clock. Returns Ok when an identity exists, was created, or no guest
/// may be created; Err carries the failure code and model-facing copy.
///
/// This preserves the synchronous no-wait contract: a `428 challenge_required` returns its
/// pending refusal immediately. Use [`ensure_guest_identity_with_options`] with
/// [`ChallengeOptions::interactive`] to present and poll the browser challenge.
pub fn ensure_guest_identity_with(
    profile: &Path,
    transport: &dyn PortalTransport,
    now: f64,
) -> Result<(), GuestMintError> {
    ensure_guest_identity_with_options(profile, transport, now, &ChallengeOptions::no_wait())
}

/// Like [`ensure_guest_identity_with`], but works a `browser-v1` challenge through the injectable
/// presenter/clock/sleeper seams (polls `/api/anonymous/challenge/status` and re-mints once).
pub fn ensure_guest_identity_with_options(
    profile: &Path,
    transport: &dyn PortalTransport,
    now: f64,
    options: &ChallengeOptions,
) -> Result<(), GuestMintError> {
    if !guest_allowed(profile) {
        return Ok(());
    }
    let state = reconcile_shared_identity(profile);
    if let Some(state) = state.as_ref().and_then(Value::as_object) {
        if !is_guest_state(&Value::Object(state.clone())) {
            return Ok(());
        }
        if state_token(&Value::Object(state.clone())).is_some() {
            clear_failure(profile);
            return Ok(());
        }
    }
    if let Some(failure) = failure_for(profile) {
        if !failure.retryable {
            return Ok(());
        }
        if now < failure.not_before {
            return Err(failure.as_error());
        }
    }
    if state.is_none() && !guest_identity_pending_with(profile, now) {
        return Ok(());
    }
    let portal_origin = crate::hosted_connectors::resolve_portal_origin(profile);
    if let Some(state) = state.as_ref().and_then(Value::as_object)
        && is_guest_state(&Value::Object(state.clone()))
    {
        let Some(anon_token) = state
            .get("anon_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
        else {
            return Ok(());
        };
        return match exchange_with_challenge(
            profile,
            state,
            &anon_token,
            &portal_origin,
            transport,
            now,
            options,
        ) {
            Ok(()) => Ok(()),
            // A reaped/claimed guest is replaced silently, once (`refresh_guest_state` +
            // `_replace_dead_guest_token`).
            Err(error) if error.code == ANON_CREDENTIAL_DEAD => {
                clear_dead_guest(profile, ANON_CREDENTIAL_DEAD, Some(&anon_token));
                mint_fresh_guest(profile, &portal_origin, transport, now, options)
            }
            Err(error) => Err(error),
        };
    }
    mint_fresh_guest(profile, &portal_origin, transport, now, options)
}

fn mint_fresh_guest(
    profile: &Path,
    portal_origin: &str,
    transport: &dyn PortalTransport,
    now: f64,
    options: &ChallengeOptions,
) -> Result<(), GuestMintError> {
    let minted = mint_guest(profile, portal_origin, transport, now)?;
    let anon_token = minted
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut state = Map::new();
    state.insert("auth_method".to_owned(), json!(ANON_AUTH_METHOD));
    state.insert("account_tier".to_owned(), json!(ANON_ACCOUNT_TIER));
    state.insert("anon_token".to_owned(), json!(anon_token));
    state.insert("client_id".to_owned(), json!(ANON_CLIENT_ID));
    state.insert(
        "portal_base_url".to_owned(),
        json!(portal_origin.trim_end_matches('/')),
    );
    for key in ["user_id", "org_id", "idle_ttl_days"] {
        if let Some(value) = minted.get(key).filter(|value| !value.is_null()) {
            state.insert(key.to_owned(), value.clone());
        }
    }
    state.insert("welcome_claim".to_owned(), json!(false));
    let state_value = Value::Object(state.clone());
    save_nous_state(profile, &state_value)
        .map_err(|_| note_failure(profile, ANON_SERVER_ERROR, None, now))?;
    write_shared_nous_state(profile, &state_value, false);
    exchange_with_challenge(
        profile,
        &state,
        &anon_token,
        portal_origin,
        transport,
        now,
        options,
    )
}

/// Production guest setup: reqwest transport and the wall clock.
pub fn ensure_guest_identity(profile: &Path) -> Option<String> {
    let now = now_epoch();
    if !guest_identity_pending_with(profile, now) && raw_nous_state(profile).is_none() {
        return None;
    }
    match ensure_guest_identity_with_options(
        profile,
        &ReqwestPortalTransport,
        now,
        &ChallengeOptions::interactive(),
    ) {
        Ok(()) => None,
        Err(error) => Some(setup_failure_copy(&error)),
    }
}

/// The browser challenge this profile is waiting on, for `free_tier.status` (default monotonic
/// challenge clock, matching [`ChallengeOptions::interactive`]).
pub fn pending_challenge(profile: &Path) -> Option<Value> {
    crate::guest_challenge::pending_challenge(profile, crate::guest_challenge::monotonic_now())
}

/// Clock-injected form of [`pending_challenge`] for tests/embedders driving a custom clock.
pub fn pending_challenge_at(profile: &Path, now: f64) -> Option<Value> {
    crate::guest_challenge::pending_challenge(profile, now)
}

/// Record a presentation hint from the desktop host for the current challenge attempt.
pub fn record_challenge_outcome(profile: &Path, url: &str, attempt: u32, outcome: &str) -> bool {
    crate::guest_challenge::record_host_outcome(
        profile,
        url,
        attempt,
        outcome,
        crate::guest_challenge::monotonic_now(),
    )
}

/// Clock-injected form of [`record_challenge_outcome`] for tests/embedders.
pub fn record_challenge_outcome_at(
    profile: &Path,
    url: &str,
    attempt: u32,
    outcome: &str,
    now: f64,
) -> bool {
    crate::guest_challenge::record_host_outcome(profile, url, attempt, outcome, now)
}

/// The portal JWT claim's `managed_tools` verdict when the token is a valid unexpired JWT
/// snapshot (literal `true` only). `None` when the token must be confirmed against the account API.
pub fn managed_tools_claimed(token: &str, now: f64) -> Option<bool> {
    let claims = crate::web::entitlement::decode_jwt_claims(token)?;
    let exp = claims.get("exp").and_then(Value::as_f64)?;
    if exp <= now + MIN_JWT_TTL_SECONDS {
        return None;
    }
    Some(claims.get("managed_tools") == Some(&Value::Bool(true)))
}

fn account_payload_managed_tools(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if object.get("error").is_some_and(Value::is_string) {
        return false;
    }
    object.get("managed_tools") == Some(&Value::Bool(true))
}

/// Probe `GET <portal>/api/oauth/account` for the `managed_tools` claim.
pub fn managed_tools_rolled_out_with(
    profile: &Path,
    transport: &dyn PortalTransport,
    now: f64,
) -> bool {
    let auth_profile = profile_for_auth(profile);
    let state = crate::web::managed::nous_state(Some(auth_profile));
    let Some(token) = state.account_token.as_deref() else {
        return false;
    };
    if let Some(claimed) = managed_tools_claimed(token, now) {
        return claimed;
    }
    let base = crate::hosted_connectors::resolve_portal_origin(profile);
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert(
        "User-Agent".to_owned(),
        format!("hermes-agent/{}", env!("CARGO_PKG_VERSION")),
    );
    let Ok(response) = transport.send(&PortalHttpRequest {
        method: "GET".to_owned(),
        url: format!("{}/api/oauth/account", base.trim_end_matches('/')),
        headers,
        body: None,
        timeout_seconds: ACCOUNT_PROBE_TIMEOUT_SECONDS,
    }) else {
        return false;
    };
    response.success() && account_payload_managed_tools(&response.body)
}

/// Production portal entitlement probe (JWT claim first, account API over reqwest second).
pub fn managed_tools_rolled_out(profile: &Path) -> bool {
    managed_tools_rolled_out_with(profile, &ReqwestPortalTransport, now_epoch())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted_connectors::{PortalHttpRequest, PortalHttpResponse};
    use std::collections::VecDeque;
    use std::sync::Arc;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[derive(Clone, Default)]
    struct QueueTransport {
        requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
        responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
    }

    impl QueueTransport {
        fn push(&self, status: u16, body: Value) {
            self.push_headers(status, body, BTreeMap::new());
        }

        fn push_headers(&self, status: u16, body: Value, headers: BTreeMap<String, String>) {
            self.responses
                .lock()
                .unwrap()
                .push_back(Ok(PortalHttpResponse {
                    status,
                    headers,
                    body,
                }));
        }

        fn requests(&self) -> Vec<PortalHttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl PortalTransport for QueueTransport {
        fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("unexpected request".to_owned()))
        }
    }

    fn jwt(claims: Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(r#"{"alg":"none"}"#);
        let payload = engine.encode(claims.to_string());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn friendly_wait_and_failure_copy_match_upstream_wording() {
        assert_eq!(friendly_wait(10.0), "a few seconds");
        assert_eq!(friendly_wait(60.0), "about a minute");
        assert_eq!(friendly_wait(120.0), "about 2 minutes");
        assert_eq!(friendly_wait(3600.0), "about an hour");
        assert_eq!(friendly_wait(7200.0), "about 2 hours");
        assert!(
            anon_failure_copy(ANON_RATE_LIMITED, Some(120.0))
                .contains("Try again in about 2 minutes.")
        );
    }

    #[test]
    fn managed_tools_claim_reads_literal_true_and_valid_ttl() {
        assert_eq!(
            managed_tools_claimed(&jwt(json!({"exp": 2_000, "managed_tools": true})), 1_000.0),
            Some(true)
        );
        assert_eq!(
            managed_tools_claimed(
                &jwt(json!({"exp": 2_000, "managed_tools": "true"})),
                1_000.0
            ),
            Some(false)
        );
        assert_eq!(
            managed_tools_claimed(&jwt(json!({"exp": 2_000})), 1_000.0),
            Some(false)
        );
        assert_eq!(
            managed_tools_claimed(&jwt(json!({"exp": 1_030, "managed_tools": true})), 1_000.0),
            None
        );
        assert_eq!(managed_tools_claimed("opaque-token", 1_000.0), None);
    }

    #[test]
    fn guest_mint_creates_persists_and_exchanges_without_network() {
        let _guard = test_lock();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"user_id": "u1", "org_id": "o1", "token": "anon_secret", "idle_ttl_days": 30}),
        );
        let access = jwt(json!({
            "exp": 2_500,
            "account_tier": "anonymous",
            "scope": "connectors:invoke",
        }));
        transport.push(
            200,
            json!({
                "access_token": access,
                "expires_in": 900,
                "inference_base_url": "https://welcome.example/v1",
            }),
        );
        assert!(guest_identity_pending_with(profile, 1_000.0));
        ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
        assert!(!guest_identity_pending_with(profile, 1_000.0));
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].url.ends_with("/api/anonymous/create"));
        assert_eq!(requests[0].body, Some(json!({})));
        assert!(requests[1].url.ends_with("/api/anonymous/token"));
        assert_eq!(requests[1].body.as_ref().unwrap()["token"], "anon_secret");
        assert_eq!(requests[1].body.as_ref().unwrap()["purpose"], "connectors");
        let store: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join("auth.json")).unwrap())
                .unwrap();
        let state = &store["providers"]["nous"];
        assert_eq!(state["auth_method"], "anonymous");
        assert_eq!(state["anon_token"], "anon_secret");
        assert_eq!(state["account_tier"], "anonymous");
        assert_eq!(state["user_id"], "u1");
        assert_eq!(state["idle_ttl_days"], 30);
        assert!(state.get("inference_base_url").is_none());
        assert!(state.get("connectors_token").is_some());
        assert!(state.get("access_token").is_none());
        assert!(crate::hosted_connectors::nous_token(profile).is_some());
        reset_guest_mint_memo();
    }

    #[test]
    fn guest_mint_inference_token_writes_access_token_and_secret_header() {
        let _guard = test_lock();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
        std::fs::write(
            profile.join(".env"),
            "HERMES_ANON_API_SECRET=s3\nHERMES_PREVIEW_FULL_CONNECTORS=true\n",
        )
        .unwrap();
        let transport = QueueTransport::default();
        transport.push(201, json!({"token": "anon_abc"}));
        let access =
            jwt(json!({"exp": 1_900, "account_tier": "anonymous", "scope": "inference:invoke"}));
        transport.push(200, json!({"access_token": access, "expires_in": 900}));
        ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
        let requests = transport.requests();
        assert_eq!(
            requests[0].headers.get("x-anonymous-api-secret").unwrap(),
            "s3"
        );
        assert_eq!(
            requests[0].body,
            Some(json!({"preview_full_connectors": true}))
        );
        let store: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join("auth.json")).unwrap())
                .unwrap();
        let state = &store["providers"]["nous"];
        assert_eq!(state["access_token"], access);
        assert_eq!(state["token_type"], "Bearer");
        assert_eq!(state["inference_base_url"], DEFAULT_NOUS_WELCOME_URL);
        assert!(state.get("connectors_token").is_none());
        reset_guest_mint_memo();
    }

    #[test]
    fn guest_mint_errors_are_memoized_with_cooldown_and_wait_copy() {
        let _guard = test_lock();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
        let transport = QueueTransport::default();
        let mut headers = BTreeMap::new();
        headers.insert("Retry-After".to_owned(), "120".to_owned());
        transport.push_headers(429, json!({"error": "temporarily_unavailable"}), headers);
        let error = ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap_err();
        assert_eq!(error.code, ANON_RATE_LIMITED);
        assert_eq!(error.retry_after, 120.0);
        assert!(error.retryable);
        assert!(error.message.contains("about 2 minutes"));
        // During the cooldown no request is made and the copy repeats.
        let error = ensure_guest_identity_with(profile, &transport, 1_050.0).unwrap_err();
        assert_eq!(error.code, ANON_RATE_LIMITED);
        assert_eq!(transport.requests().len(), 1);
        assert!(
            guest_setup_failure(profile)
                .unwrap()
                .starts_with(SETUP_FAILED)
        );
        // After the cooldown a new request is made and a success clears the memo.
        transport.push(200, json!({"token": "anon_ok"}));
        transport.push(200, json!({"access_token": jwt(json!({"exp": 2_000}))}));
        ensure_guest_identity_with(profile, &transport, 1_200.0).unwrap();
        assert_eq!(transport.requests().len(), 3);
        assert!(guest_setup_failure(profile).is_none());
        reset_guest_mint_memo();
    }

    #[test]
    fn guest_mint_terminal_refusal_ends_pending_and_does_not_retry() {
        let _guard = test_lock();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
        let transport = QueueTransport::default();
        transport.push(404, json!({"error": "not_found"}));
        let error = ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap_err();
        assert_eq!(error.code, ANON_GATE_CLOSED);
        assert!(!error.retryable);
        assert!(!guest_identity_pending_with(profile, 1_001.0));
        ensure_guest_identity_with(profile, &transport, 1_001.0).unwrap();
        assert_eq!(transport.requests().len(), 1);
        // nous.guest: false never mints.
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: false\n").unwrap();
        reset_guest_mint_memo();
        assert!(!guest_identity_pending_with(profile, 1_000.0));
        ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn guest_mint_resumes_exchange_from_stored_anon_token() {
        let _guard = test_lock();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
        std::fs::write(
            profile.join("auth.json"),
            json!({"providers": {"nous": {
                "auth_method": "anonymous",
                "anon_token": "anon_stored",
                "portal_base_url": "https://portal.example",
            }}})
            .to_string(),
        )
        .unwrap();
        let transport = QueueTransport::default();
        transport.push(200, json!({"access_token": jwt(json!({"exp": 2_000}))}));
        ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].url.ends_with("/api/anonymous/token"));
        assert_eq!(requests[0].body.as_ref().unwrap()["token"], "anon_stored");
        reset_guest_mint_memo();
    }

    #[test]
    fn managed_tools_probe_uses_claim_then_account_api_and_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        let token = jwt(json!({
            "exp": 2_000,
            "managed_tools": true,
            "account_tier": "named",
        }));
        std::fs::write(
            profile.join("auth.json"),
            json!({"providers": {"nous": {"access_token": token}}}).to_string(),
        )
        .unwrap();
        let transport = QueueTransport::default();
        assert!(managed_tools_rolled_out_with(profile, &transport, 1_000.0));
        assert!(transport.requests().is_empty());

        let opaque = "opaque-token";
        std::fs::write(
            profile.join("auth.json"),
            json!({"providers": {"nous": {"access_token": opaque}}}).to_string(),
        )
        .unwrap();
        transport.push(200, json!({"managed_tools": true}));
        assert!(managed_tools_rolled_out_with(profile, &transport, 1_000.0));
        let requests = transport.requests();
        assert_eq!(
            requests[0].url,
            "https://portal.nousresearch.com/api/oauth/account"
        );
        assert_eq!(requests[0].headers["Authorization"], "Bearer opaque-token");

        transport.push(200, json!({"managed_tools": "true"}));
        assert!(!managed_tools_rolled_out_with(profile, &transport, 1_000.0));
        transport.push(500, json!({"error": "down"}));
        assert!(!managed_tools_rolled_out_with(profile, &transport, 1_000.0));
    }
}
