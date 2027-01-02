#![forbid(unsafe_code)]

//! Profile-backed Portal billing/usage/subscription RPC backend depth: normalized account
//! snapshot usage model + plan chrome, deterministic injectable Portal/account seams and
//! fail-open envelopes.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use hermes_providers::nous_account::{
    PortalAccountError, PortalAccountOptions, PortalAccountSeams,
};
use hermes_rpc::BillingBackend;
use hermes_rpc::billing_portal::{BillingPortal, PortalBillingError, ProfileBillingBackend};
use serde_json::{Value, json};
use tempfile::tempdir;

const NOW: f64 = 1_000.0;

fn fixed_options() -> PortalAccountOptions {
    PortalAccountOptions {
        force_fresh: false,
        min_jwt_ttl_seconds: 60,
        wall_now: NOW,
        monotonic_now: 10.0,
    }
}

struct FakeSeams {
    document: Mutex<Value>,
    account: Mutex<Value>,
    fetch_calls: AtomicUsize,
    env: BTreeMap<String, String>,
}

impl FakeSeams {
    fn new(access_token: &str, portal_base: &str, account: Value) -> Self {
        Self {
            document: Mutex::new(json!({
                "version": 1,
                "providers": {
                    "nous": {
                        "access_token": access_token,
                        "portal_base_url": portal_base,
                    }
                }
            })),
            account: Mutex::new(account),
            fetch_calls: AtomicUsize::new(0),
            env: BTreeMap::new(),
        }
    }

    fn fetches(&self) -> usize {
        self.fetch_calls.load(Ordering::SeqCst)
    }
}

impl PortalAccountSeams for FakeSeams {
    fn auth_document(&self, _profile: &Path) -> Result<Option<Value>, PortalAccountError> {
        Ok(Some(self.document.lock().unwrap().clone()))
    }

    fn fetch_account(
        &self,
        _portal_base_url: &str,
        _token: &str,
    ) -> Result<Value, PortalAccountError> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.account.lock().unwrap().clone())
    }

    fn env(&self, _profile: &Path, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
}

struct FakePortal {
    state: Result<Value, Box<PortalBillingError>>,
    subscription: Result<Value, Box<PortalBillingError>>,
    calls: Mutex<Vec<String>>,
}

impl FakePortal {
    fn ok(state: Value, subscription: Value) -> Self {
        Self {
            state: Ok(state),
            subscription: Ok(subscription),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn errors(state: Box<PortalBillingError>, subscription: Box<PortalBillingError>) -> Self {
        Self {
            state: Err(state),
            subscription: Err(subscription),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl BillingPortal for FakePortal {
    fn get_json(
        &self,
        _profile_root: &Path,
        endpoint: &str,
        _timeout_seconds: f64,
    ) -> Result<Value, Box<PortalBillingError>> {
        self.calls.lock().unwrap().push(endpoint.to_owned());
        match endpoint {
            "/api/billing/state" => self.state.clone(),
            "/api/billing/subscription" => self.subscription.clone(),
            _ => Err(PortalBillingError::failure("unknown endpoint")),
        }
    }
}

fn write_profile(root: &Path, access_token: &str, portal_base: &str) {
    std::fs::write(
        root.join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": access_token,
                    "portal_base_url": portal_base,
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn credit_account() -> Value {
    json!({
        "subscription": {
            "plan": "Plus",
            "monthly_credits": 20.0,
            "credits_remaining": 14.0,
            "current_period_end": "2026-07-01"
        },
        "paid_service_access": {
            "allowed": true,
            "paid_access": true,
            "subscription_credits_remaining": 14.0,
            "purchased_credits_remaining": 12.0,
            "total_usable_credits": 26.0
        }
    })
}

fn window_account() -> Value {
    let now_ms = chrono::Utc::now().timestamp_millis();
    json!({
        "subscription": {"plan": "Window Plan"},
        "paid_service_access": {
            "allowed": true,
            "paid_access": true,
            "purchased_credits_remaining": 5.0
        },
        "usage_window": {
            "gauges": [
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 1000, "resets_at_ms": now_ms + 3_600_000},
                {"id": "week", "scope": "all", "label": "This week", "used_bp": 500, "resets_at_ms": now_ms + 86_400_000}
            ],
            "featured_model_ids": ["vendor/top"],
            "keep_going_on_credits": false
        }
    })
}

#[test]
fn usage_bars_uses_normalized_account_snapshot_and_reuses_the_cache() {
    let profile = tempdir().unwrap();
    let seams = std::sync::Arc::new(FakeSeams::new(
        "opaque",
        "https://portal.example",
        credit_account(),
    ));
    let backend = ProfileBillingBackend::new()
        .with_account_seams(seams.clone())
        .with_account_options(fixed_options());
    let bars = backend.usage_bars(profile.path());
    assert_eq!(bars["ok"], true);
    assert_eq!(bars["available"], true);
    assert_eq!(bars["status"], "healthy");
    assert_eq!(bars["plan_name"], "Plus");
    assert_eq!(bars["renews_at"], "2026-07-01");
    assert_eq!(bars["renews_display"], "Jul 1, 2026");
    assert_eq!(bars["subscription_remaining_display"], "$14.00");
    assert_eq!(bars["topup_remaining_display"], "$12.00");
    assert_eq!(bars["total_spendable_display"], "$26.00");
    assert_eq!(bars["has_topup"], true);
    assert_eq!(bars["plan_bar"]["kind"], "plan");
    assert_eq!(bars["plan_bar"]["pct_used"], 30);
    assert_eq!(bars["plan_bar"]["fill_fraction"], 0.7);
    assert_eq!(bars["topup_bar"]["kind"], "topup");
    assert_eq!(bars["topup_bar"]["fill_fraction"], 1.0);
    assert_eq!(seams.fetches(), 1);

    // A second read within the snapshot TTL uses the cached normalized account snapshot.
    let again = backend.usage_bars(profile.path());
    assert_eq!(again, bars);
    assert_eq!(seams.fetches(), 1);
}

#[test]
fn billing_state_attaches_snapshot_usage_and_window_plan_usage() {
    let profile = tempdir().unwrap();
    write_profile(profile.path(), "opaque", "https://portal.example");
    let seams = std::sync::Arc::new(FakeSeams::new(
        "opaque",
        "https://portal.example",
        window_account(),
    ));
    let portal = std::sync::Arc::new(FakePortal::ok(
        json!({
            "org": {"id": "o1", "slug": "acme", "name": "Acme", "role": "OWNER"},
            "balanceUsd": "142.5",
            "cliBillingEnabled": true,
            "chargePresets": ["100", "250"],
            "bounds": {"minUsd": "10", "maxUsd": "10000"},
            "card": {"brand": "visa", "last4": "4242", "resolvedVia": "subPin"},
            "keepGoingOnCredits": {"enabled": false},
        }),
        json!({}),
    ));
    let backend = ProfileBillingBackend::new()
        .with_portal(portal.clone())
        .with_account_seams(seams.clone())
        .with_account_options(fixed_options());
    let state = backend.state(profile.path());
    assert_eq!(state["ok"], true);
    assert_eq!(state["logged_in"], true);
    assert_eq!(state["org_name"], "Acme");
    assert_eq!(state["balance_usd"], "142.5");
    assert_eq!(state["balance_display"], "$142.50");
    assert_eq!(state["charge_presets"], json!(["100", "250"]));
    assert_eq!(state["charge_presets_display"], json!(["$100", "$250"]));
    assert_eq!(state["is_admin"], true);
    assert_eq!(state["can_change_plan"], true);
    assert_eq!(state["can_charge"], true);
    assert_eq!(state["card"]["masked"], "visa ····4242");
    assert_eq!(state["keep_going_on_credits"], false);
    assert_eq!(
        state["portal_url"],
        "https://portal.example/billing?topup=open"
    );
    // Window plans carry plan_usage gauges and no two-bar usage model availability.
    assert_eq!(state["usage"]["available"], false);
    assert_eq!(state["plan_usage"]["kind"], "usage_window");
    assert_eq!(state["plan_usage"]["plan"], "Window Plan");
    assert_eq!(state["plan_usage"]["gauges"].as_array().unwrap().len(), 2);
    assert_eq!(state["plan_usage"]["credits_pay"], false);
    assert_eq!(seams.fetches(), 1);
    assert_eq!(
        portal.calls.lock().unwrap().as_slice(),
        ["/api/billing/state"]
    );
}

#[test]
fn subscription_state_serializes_tiers_usage_and_fail_open_envelopes() {
    let profile = tempdir().unwrap();
    write_profile(profile.path(), "opaque", "https://portal.example");
    let seams = std::sync::Arc::new(FakeSeams::new(
        "opaque",
        "https://portal.example",
        credit_account(),
    ));
    let portal = std::sync::Arc::new(FakePortal::ok(
        json!({}),
        json!({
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
                "cancellationEffectiveAt": "2026-07-01"
            },
            "tiers": [
                {"tierId": "free", "name": "Free", "tierOrder": 0, "dollarsPerMonthDisplay": "0", "monthlyCredits": "0", "isEnabled": true},
                {"tierId": "plus", "name": "Plus", "tierOrder": 1, "dollarsPerMonthDisplay": "20", "monthlyCredits": "1000", "isCurrent": true}
            ]
        }),
    ));
    let backend = ProfileBillingBackend::new()
        .with_portal(portal)
        .with_account_seams(seams.clone())
        .with_account_options(fixed_options());
    let sub = backend.subscription_state(profile.path());
    assert_eq!(sub["ok"], true);
    assert_eq!(sub["logged_in"], true);
    assert_eq!(sub["org_name"], "Acme");
    assert_eq!(sub["org_id"], "org_1");
    assert_eq!(sub["paid_plan"], true);
    assert_eq!(sub["is_admin"], true);
    assert_eq!(sub["can_change_plan"], true);
    assert_eq!(sub["context"], "team");
    assert_eq!(sub["current"]["tier_id"], "plus");
    assert_eq!(sub["current"]["pending_downgrade_display"], "Jul 1, 2026");
    assert_eq!(sub["tiers"][0]["dollars_per_month_display"], "$0");
    assert_eq!(sub["tiers"][1]["dollars_per_month_display"], "$20");
    assert_eq!(sub["tiers"][1]["is_current"], true);
    assert_eq!(sub["usage"]["available"], true);
    assert_eq!(sub["usage"]["status"], "healthy");
    assert!(sub.get("plan_usage").is_some_and(Value::is_null));

    // Auth failure keeps the existing logged-out subscription envelope; a non-auth state
    // failure carries the error message with usage unavailable.
    let failing =
        ProfileBillingBackend::new().with_portal(std::sync::Arc::new(FakePortal::errors(
            PortalBillingError::failure("portal exploded"),
            PortalBillingError::auth(
                "Not logged into Nous Portal — run `hermes portal` to log in.",
            ),
        )));
    assert_eq!(
        failing.subscription_state(profile.path()),
        json!({"ok": true, "logged_in": false, "error": "could not load subscription state"})
    );
    let state = failing.state(profile.path());
    assert_eq!(state["ok"], true);
    assert_eq!(state["logged_in"], false);
    assert_eq!(state["error"], "portal exploded");
    assert_eq!(state["usage"], json!({"available": false}));
    assert_eq!(state["plan_usage"], Value::Null);

    let auth_failing =
        ProfileBillingBackend::new().with_portal(std::sync::Arc::new(FakePortal::errors(
            PortalBillingError::auth(
                "Not logged into Nous Portal — run `hermes portal` to log in.",
            ),
            PortalBillingError::auth(
                "Not logged into Nous Portal — run `hermes portal` to log in.",
            ),
        )));
    let state = auth_failing.state(profile.path());
    assert_eq!(state["logged_in"], false);
    assert_eq!(state["error"], Value::Null);
}
