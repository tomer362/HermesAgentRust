//! Billing / subscription / usage RPCs (`billing.*`, `subscription.*`, `usage.bars`).
//!
//! Mirrors upstream `tui_gateway/methods_session.py` + `billing_view.py`: routes are fail-open and
//! answer structured envelopes (`{ok, error, ...}`) rather than JSON-RPC errors. The Nous Portal
//! HTTP client is external, so reads/actions route through an injectable [`BillingBackend`] seam;
//! the default answers the logged-out/portal-unavailable envelopes and validates request fields
//! with upstream's `invalid_request`/`invalid_charge_id` messages.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

/// Injectable billing portal seam. Defaults model a logged-out/unreachable portal.
pub trait BillingBackend: Send + Sync {
    fn state(&self, _profile_root: &Path) -> Value {
        logged_out_state()
    }

    fn usage_bars(&self, _profile_root: &Path) -> Value {
        json!({"ok": true, "available": false})
    }

    fn subscription_state(&self, _profile_root: &Path) -> Value {
        json!({"ok": true, "logged_in": false, "error": "could not load subscription state"})
    }

    /// Portal mutation/action route: `subscription.preview`, `subscription.change`,
    /// `subscription.resume`, `subscription.upgrade`, `billing.charge`,
    /// `billing.charge_status`, `billing.auto_reload`, `billing.keep_going_on_credits`,
    /// `billing.step_up`.
    fn call(&self, _method: &str, _params: &Map<String, Value>) -> Value {
        billing_error_envelope(
            "invalid_token",
            "Not logged into Nous Portal — run `hermes portal` to log in.",
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UnavailableBillingBackend;

impl BillingBackend for UnavailableBillingBackend {}

fn billing_error_envelope(error: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "error": error,
        "message": message,
        "portal_url": null,
        "retry_after": null,
        "payload": {},
        "actor": null,
        "code": null,
        "recovery": null,
    })
}

fn invalid_request(message: &str) -> Value {
    json!({"ok": false, "error": "invalid_request", "message": message})
}

fn logged_out_state() -> Value {
    json!({
        "ok": true,
        "logged_in": false,
        "free_tier_account": false,
        "free_tier_model": null,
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
    })
}

fn new_idempotency_key() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn nonempty_string(params: &Map<String, Value>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn with_echo_key(mut value: Value, key: &str) -> Value {
    if let Some(object) = value.as_object_mut() {
        object
            .entry("idempotency_key".to_owned())
            .or_insert_with(|| json!(key));
    }
    value
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    backend: &dyn BillingBackend,
) -> Result<Value, RpcError> {
    let result = match method {
        "billing.state" => backend.state(profile_root),
        "usage.bars" => backend.usage_bars(profile_root),
        "subscription.state" => backend.subscription_state(profile_root),
        "subscription.preview" => {
            if nonempty_string(params, "subscription_type_id").is_none() {
                invalid_request("subscription_type_id is required")
            } else {
                backend.call(method, params)
            }
        }
        "subscription.change" => {
            let cancel = params
                .get("cancel")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !cancel && nonempty_string(params, "subscription_type_id").is_none() {
                invalid_request("subscription_type_id or cancel is required")
            } else {
                backend.call(method, params)
            }
        }
        "subscription.resume" => backend.call(method, params),
        "subscription.upgrade" => {
            if nonempty_string(params, "subscription_type_id").is_none() {
                invalid_request("subscription_type_id is required")
            } else {
                let key =
                    nonempty_string(params, "idempotency_key").unwrap_or_else(new_idempotency_key);
                with_echo_key(backend.call(method, params), &key)
            }
        }
        "billing.charge" => {
            if params.get("amount_usd").is_none_or(Value::is_null) {
                invalid_request("amount_usd is required")
            } else {
                let key =
                    nonempty_string(params, "idempotency_key").unwrap_or_else(new_idempotency_key);
                with_echo_key(backend.call(method, params), &key)
            }
        }
        "billing.charge_status" => {
            if nonempty_string(params, "charge_id").is_none() {
                json!({
                    "ok": false,
                    "error": "invalid_charge_id",
                    "message": "charge_id is required",
                })
            } else {
                backend.call(method, params)
            }
        }
        "billing.auto_reload" => {
            if params.get("threshold").is_none_or(Value::is_null)
                || params.get("top_up_amount").is_none_or(Value::is_null)
            {
                invalid_request("threshold and top_up_amount are required")
            } else {
                backend.call(method, params)
            }
        }
        "billing.keep_going_on_credits" => {
            if !matches!(params.get("enabled"), Some(Value::Bool(_))) {
                invalid_request("enabled (bool) is required")
            } else {
                backend.call(method, params)
            }
        }
        "billing.step_up" => {
            let mut value = backend.call(method, params);
            if let Some(object) = value.as_object_mut() {
                object
                    .entry("granted".to_owned())
                    .or_insert_with(|| json!(false));
            }
            value
        }
        _ => {
            return Err(RpcError::new(
                crate::protocol::METHOD_NOT_FOUND,
                crate::protocol::unknown_method_message(method),
            ));
        }
    };
    Ok(result)
}
