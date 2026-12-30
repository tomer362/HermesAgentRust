//! Nous free-tier RPCs (`free_tier.status`, `provision`, `ack_notice`, `claim_nudge`,
//! `challenge_result`).
//!
//! Local identity state lives in the profile's `auth.json` `providers.nous` block (the anonymous
//! `auth_method` value) and sign-in offer schedules in `<profile>/free_tier/*.json`, mirroring
//! upstream `hermes_cli/anon_auth.py` + `free_tier_offer.py`. Minting/portal calls route through
//! the injectable [`FreeTierBackend`] seam; the default fails closed with no network I/O.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_providers::oauth::nous::is_guest_state;
use hermes_providers::oauth::store::{self, ActiveMode};
use serde_json::{Map, Value, json};

use crate::files;
use crate::protocol::{RpcError, refusal_detail};

pub const GUEST_MODEL: &str = "nous/welcome";
pub const FREE_TIER_LABEL: &str = "Nous · free tier";
pub const WELCOME_CLAIM_FLAG: &str = "welcome_claim";
pub const GUEST_NOTICE_FLAG: &str = "guest_notice_shown";
pub const CONNECTED_APP_FLAG: &str = "has_connected_app";

pub const OFFER_DELAY_S: i64 = 180;
pub const REOFFER_AFTER_S: [i64; 3] = [60 * 60, 4 * 60 * 60, 24 * 60 * 60];

const E_ACK: i32 = 5091;
const E_PROVISION: i32 = 5092;
const E_NUDGE: i32 = 5093;

/// A refused portal mint/claim, in upstream's wire failure shape.
#[derive(Clone, Debug)]
pub struct FreeTierFailure {
    pub message: String,
    pub error_code: String,
    pub retryable: bool,
    pub retry_after: Option<i64>,
    pub challenge: Option<Value>,
}

impl FreeTierFailure {
    fn unavailable() -> Self {
        Self {
            message: "The Nous service couldn't be reached. Check your internet connection and try again.".to_owned(),
            error_code: "anon_unreachable".to_owned(),
            retryable: false,
            retry_after: None,
            challenge: None,
        }
    }

    fn to_fields(&self, payload: &mut Map<String, Value>) {
        payload.insert("error".to_owned(), json!(self.message));
        payload.insert("error_code".to_owned(), json!(self.error_code));
        payload.insert("retryable".to_owned(), json!(self.retryable));
        payload.insert("retry_after".to_owned(), json!(self.retry_after));
    }
}

/// Injectable free-tier portal/provider seam.
pub trait FreeTierBackend: Send + Sync {
    /// Claim/mint the welcome-trial guest identity. Success returns the `providers.nous` state
    /// object to persist (with `auth_method: "anonymous"` and `welcome_claim: true`).
    fn provision(&self, _profile_root: &Path) -> Result<Value, FreeTierFailure> {
        Err(FreeTierFailure::unavailable())
    }

    /// A browser challenge the account service is waiting on, if any.
    fn pending_challenge(&self, _profile_root: &Path) -> Option<Value> {
        None
    }
}

pub(crate) struct UnavailableFreeTierBackend;

impl FreeTierBackend for UnavailableFreeTierBackend {}

#[derive(Clone)]
struct PendingChallenge {
    payload: Value,
    expires_at: f64,
    outcome: Option<String>,
}

#[derive(Default)]
pub(crate) struct FreeTierState {
    last_failure: Option<FreeTierFailure>,
    pending: Option<PendingChallenge>,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn guest_state(profile_root: &Path) -> Option<Value> {
    store::load_provider_state(profile_root, "nous")
}

fn guest_allowed(profile_root: &Path) -> bool {
    let Ok(raw) = hermes_config::profile_config::read_config(profile_root) else {
        return false;
    };
    let merged = hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
    hermes_config::document::get_path(&merged, "nous.guest")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn free_inference_active(state: Option<&Value>, allowed: bool) -> bool {
    allowed
        && state.is_some_and(|state| {
            is_guest_state(state)
                && state.get(WELCOME_CLAIM_FLAG).and_then(Value::as_bool) == Some(true)
        })
}

fn trial_claimable(has_guest: bool, active: bool, allowed: bool) -> bool {
    allowed && !active && !has_guest
}

fn set_guest_flag(profile_root: &Path, flag: &str) -> Result<Option<Value>, String> {
    let Some(mut state) = guest_state(profile_root) else {
        return Ok(None);
    };
    if !is_guest_state(&state) {
        return Ok(None);
    }
    if state.get(flag).and_then(Value::as_bool) == Some(true) {
        return Ok(Some(state));
    }
    let Some(object) = state.as_object_mut() else {
        return Ok(None);
    };
    object.insert(flag.to_owned(), json!(true));
    store::save_provider_state(profile_root, "nous", &state, ActiveMode::Keep)
        .map_err(|error| error.to_string())?;
    Ok(Some(state))
}

fn offer_path(profile_root: &Path, kind: &str) -> PathBuf {
    let file = if kind == "connector" {
        "connector_offer.json"
    } else {
        "sign_in_offer.json"
    };
    profile_root.join("free_tier").join(file)
}

fn read_offer(profile_root: &Path, kind: &str) -> Map<String, Value> {
    let Ok(raw) = std::fs::read_to_string(offer_path(profile_root, kind)) else {
        return Map::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return Map::new();
    };
    if map.get("first_task_at").and_then(Value::as_f64).is_none() {
        return Map::new();
    }
    map
}

fn write_offer(profile_root: &Path, kind: &str, value: &Map<String, Value>) -> Result<(), String> {
    let bytes =
        serde_json::to_vec(&Value::Object(value.clone())).map_err(|error| error.to_string())?;
    files::atomic_replace(&offer_path(profile_root, kind), &bytes)
        .map_err(|error| error.to_string())
}

fn offer_eligible(profile_root: &Path, kind: &str) -> bool {
    let state = guest_state(profile_root);
    let allowed = guest_allowed(profile_root);
    if kind == "trial" {
        free_inference_active(state.as_ref(), allowed)
    } else {
        allowed
            && state.as_ref().is_some_and(|state| {
                is_guest_state(state)
                    && state.get(CONNECTED_APP_FLAG).and_then(Value::as_bool) == Some(true)
                    && !free_inference_active(Some(state), allowed)
            })
    }
}

fn offer_due_at(offer: &Map<String, Value>) -> Option<f64> {
    let first = offer.get("first_task_at").and_then(Value::as_f64)?;
    let offers = offer
        .get("offers")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;
    let last_task = offer
        .get("last_task_at")
        .and_then(Value::as_f64)
        .unwrap_or(first);
    if offers == 0 {
        return Some(first + OFFER_DELAY_S as f64);
    }
    let last_offer = offer
        .get("last_offered_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if last_task <= last_offer {
        return None;
    }
    let index = offers.min(REOFFER_AFTER_S.len() - 1);
    Some((last_task + OFFER_DELAY_S as f64).max(last_offer + REOFFER_AFTER_S[index] as f64))
}

fn offer_due_in(profile_root: &Path, kind: &str) -> Option<i64> {
    if !offer_eligible(profile_root, kind) {
        return None;
    }
    let due = offer_due_at(&read_offer(profile_root, kind))?;
    Some((due - now_secs()).ceil().max(0.0) as i64)
}

fn visible_challenge(
    state: &mut FreeTierState,
    backend: &dyn FreeTierBackend,
    profile_root: &Path,
) -> Option<Value> {
    if state.pending.is_none()
        && let Some(payload) = backend.pending_challenge(profile_root)
        && payload.is_object()
        && payload.get("url").and_then(Value::as_str).is_some()
    {
        let expires_in = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(600.0)
            .clamp(30.0, 900.0);
        state.pending = Some(PendingChallenge {
            payload,
            expires_at: now_secs() + expires_in,
            outcome: None,
        });
    }
    let now = now_secs();
    if state
        .pending
        .as_ref()
        .is_some_and(|pending| pending.expires_at <= now)
    {
        state.pending = None;
    }
    let pending = state.pending.as_ref()?;
    if let Some(outcome) = pending.outcome.as_deref()
        && !matches!(outcome, "timeout" | "error")
    {
        return None;
    }
    let mut payload = pending.payload.as_object()?.clone();
    payload.insert(
        "expires_in".to_owned(),
        json!((pending.expires_at - now).ceil().max(0.0) as i64),
    );
    Some(Value::Object(payload))
}

fn refresh_pending(state: &mut FreeTierState, backend: &dyn FreeTierBackend, profile_root: &Path) {
    if state.pending.is_some() {
        return;
    }
    if let Some(payload) = backend.pending_challenge(profile_root)
        && payload.is_object()
        && payload.get("url").and_then(Value::as_str).is_some()
    {
        let expires_in = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(600.0)
            .clamp(30.0, 900.0);
        state.pending = Some(PendingChallenge {
            payload,
            expires_at: now_secs() + expires_in,
            outcome: None,
        });
    }
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    state: &mut FreeTierState,
    backend: &dyn FreeTierBackend,
) -> Result<Value, RpcError> {
    match method {
        "free_tier.status" => {
            let guest = guest_state(profile_root);
            let has_guest = guest.as_ref().is_some_and(is_guest_state);
            let allowed = guest_allowed(profile_root);
            let available = free_inference_active(guest.as_ref(), allowed);
            let claimable = trial_claimable(has_guest, available, allowed);
            let enabled = available || claimable;
            let notice_pending = available
                && guest
                    .as_ref()
                    .and_then(|state| state.get(GUEST_NOTICE_FLAG))
                    .and_then(Value::as_bool)
                    != Some(true);
            let mut payload = Map::new();
            payload.insert("has_guest".to_owned(), json!(has_guest));
            payload.insert("enabled".to_owned(), json!(enabled));
            payload.insert("available".to_owned(), json!(available));
            payload.insert("notice_pending".to_owned(), json!(notice_pending));
            payload.insert("model".to_owned(), json!(GUEST_MODEL));
            payload.insert("label".to_owned(), json!(FREE_TIER_LABEL));
            if let Some(due_in) = offer_due_in(profile_root, "trial") {
                payload.insert("nudge_due_in".to_owned(), json!(due_in));
            }
            if let Some(due_in) = offer_due_in(profile_root, "connector") {
                payload.insert("connector_nudge_due_in".to_owned(), json!(due_in));
            }
            if enabled
                && !has_guest
                && let Some(failure) = state.last_failure.as_ref()
            {
                failure.to_fields(&mut payload);
            }
            if let Some(challenge) = visible_challenge(state, backend, profile_root) {
                payload.insert("challenge".to_owned(), challenge);
            }
            Ok(Value::Object(payload))
        }
        "free_tier.provision" => {
            let guest = guest_state(profile_root);
            let has_guest = guest.as_ref().is_some_and(is_guest_state);
            let allowed = guest_allowed(profile_root);
            let active = free_inference_active(guest.as_ref(), allowed);
            if active {
                return Ok(json!({"has_guest": true, "enabled": true}));
            }
            if !allowed {
                return Ok(json!({"has_guest": has_guest, "enabled": false}));
            }
            match backend.provision(profile_root) {
                Ok(value) if value.is_object() && is_guest_state(&value) => {
                    store::save_provider_state(profile_root, "nous", &value, ActiveMode::IfUnset)
                        .map_err(|error| RpcError::new(E_PROVISION, error.to_string()))?;
                    state.last_failure = None;
                    let active = free_inference_active(Some(&value), true);
                    Ok(json!({
                        "has_guest": true,
                        "enabled": active || trial_claimable(true, active, true),
                    }))
                }
                Ok(_) => {
                    let failure = FreeTierFailure {
                        message: "free-tier provisioning returned an invalid identity".to_owned(),
                        error_code: "anon_server_error".to_owned(),
                        retryable: true,
                        retry_after: None,
                        challenge: None,
                    };
                    let mut payload = Map::new();
                    payload.insert("has_guest".to_owned(), json!(has_guest));
                    payload.insert("enabled".to_owned(), json!(true));
                    failure.to_fields(&mut payload);
                    state.last_failure = Some(failure);
                    Ok(Value::Object(payload))
                }
                Err(failure) => {
                    if let Some(payload) = failure.challenge.clone() {
                        let expires_in = payload
                            .get("expires_in")
                            .and_then(Value::as_f64)
                            .unwrap_or(600.0);
                        state.pending = Some(PendingChallenge {
                            payload,
                            expires_at: now_secs() + expires_in,
                            outcome: None,
                        });
                    }
                    let mut payload = Map::new();
                    payload.insert("has_guest".to_owned(), json!(has_guest));
                    payload.insert("enabled".to_owned(), json!(true));
                    failure.to_fields(&mut payload);
                    state.last_failure = Some(failure);
                    Ok(Value::Object(payload))
                }
            }
        }
        "free_tier.ack_notice" => match set_guest_flag(profile_root, GUEST_NOTICE_FLAG) {
            Ok(state) => Ok(json!({"acked": state.is_some()})),
            Err(error) => Err(RpcError::new(E_ACK, error)),
        },
        "free_tier.claim_nudge" => {
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .unwrap_or("trial");
            if !matches!(kind, "trial" | "connector") {
                return Err(RpcError::new(
                    E_NUDGE,
                    format!("unknown free-tier nudge kind: {kind}"),
                ));
            }
            if offer_due_in(profile_root, kind) != Some(0) {
                return Ok(json!({"claimed": false}));
            }
            let mut offer = read_offer(profile_root, kind);
            let offers = offer
                .get("offers")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0)
                + 1;
            offer.insert("offers".to_owned(), json!(offers));
            offer.insert("last_offered_at".to_owned(), json!(now_secs()));
            write_offer(profile_root, kind, &offer)
                .map_err(|error| RpcError::new(E_NUDGE, error))?;
            Ok(json!({"claimed": true}))
        }
        "free_tier.challenge_result" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    refusal_detail("invalid_params", "invalid_params", Some("url"), None)
                })?;
            let outcome = params
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|outcome| {
                    matches!(
                        *outcome,
                        "done"
                            | "failed"
                            | "closed"
                            | "timeout"
                            | "refused"
                            | "error"
                            | "unsupported"
                    )
                })
                .ok_or_else(|| {
                    refusal_detail("invalid_params", "invalid_params", Some("outcome"), None)
                })?;
            let attempt = params.get("attempt").and_then(Value::as_i64).unwrap_or(0);
            refresh_pending(state, backend, profile_root);
            let accepted = state.pending.as_mut().is_some_and(|pending| {
                let pending_url = pending
                    .payload
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pending_attempt = pending
                    .payload
                    .get("attempt")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if pending_url == url && pending_attempt == attempt && pending.outcome.is_none() {
                    pending.outcome = Some(outcome.to_owned());
                    true
                } else {
                    false
                }
            });
            Ok(json!({"accepted": accepted}))
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}

/// `billing.state` answers the welcome trial locally without a portal call (`free_tier_account`
/// true and `free_tier_model` = `nous/welcome`).
pub(crate) fn billing_state_override(profile_root: &Path) -> Option<Value> {
    let guest = guest_state(profile_root);
    let allowed = guest_allowed(profile_root);
    if !free_inference_active(guest.as_ref(), allowed) {
        return None;
    }
    Some(json!({
        "ok": true,
        "logged_in": false,
        "free_tier_account": true,
        "free_tier_model": GUEST_MODEL,
        "org_name": null,
        "org_slug": null,
        "role": null,
        "is_admin": null,
        "can_change_plan": null,
        "can_charge": null,
        "balance_usd": null,
        "balance_display": "—",
        "cli_billing_enabled": false,
        "charge_presets": [],
        "charge_presets_display": [],
        "min_usd": null,
        "max_usd": null,
        "card": null,
        "payment_method": null,
        "monthly_cap": null,
        "auto_reload": null,
        "keep_going_on_credits": null,
        "portal_url": null,
        "error": null,
        "usage": {"available": false},
        "plan_usage": null,
    }))
}
