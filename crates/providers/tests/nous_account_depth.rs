#![forbid(unsafe_code)]

//! Normalized Nous Portal account snapshots, identity-bound cache TTL, cached/error entitlement
//! copy and picker usage seams (`hermes_cli/nous_account.py`,
//! `hermes_cli/model_picker_usage.py`).

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use hermes_providers::model_picker_usage::{PickerUsage, nous_picker_usage_with};
use hermes_providers::nous_account::{
    BillingLookupFailure, EntitlementMessageOptions, FREE_TIER_NEEDS_ACCOUNT,
    FREE_TIER_NEEDS_ACCOUNT_CHAT, NousAccountInfoSource, NousPaidServiceAccessInfo,
    NousPortalAccountInfo, NousUsageWindowInfo, PortalAccountError, PortalAccountOptions,
    PortalAccountSeams, account_identity, cached_nous_portal_account_info_at,
    format_nous_portal_entitlement_message, format_usage_window_block_guidance,
    get_nous_portal_account_info_with, held_connectors_token, info_from_account_payload,
    info_from_valid_jwt, nous_policy_notice, nous_portal_billing_url, nous_portal_topup_url,
    reset_nous_portal_account_info_cache, stored_token_account_info_with,
};
use serde_json::{Value, json};
use tempfile::tempdir;

const NOW: f64 = 1_000.0;

fn jwt(claims: Value) -> String {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = engine.encode(claims.to_string());
    format!("{header}.{payload}.sig")
}

fn options(force_fresh: bool, wall_now: f64, monotonic_now: f64) -> PortalAccountOptions {
    PortalAccountOptions {
        force_fresh,
        min_jwt_ttl_seconds: 60,
        wall_now,
        monotonic_now,
    }
}

struct FakeSeams {
    document: Mutex<Value>,
    fetch_results: Mutex<VecDeque<Result<Value, PortalAccountError>>>,
    fetched: Mutex<Vec<(String, String)>>,
    resolver_calls: AtomicUsize,
    guest_allowed: bool,
    env: BTreeMap<String, String>,
}

impl FakeSeams {
    fn new(document: Value) -> Self {
        Self {
            document: Mutex::new(document),
            fetch_results: Mutex::new(VecDeque::new()),
            fetched: Mutex::new(Vec::new()),
            resolver_calls: AtomicUsize::new(0),
            guest_allowed: true,
            env: BTreeMap::new(),
        }
    }

    fn with_guest_allowed(mut self, allowed: bool) -> Self {
        self.guest_allowed = allowed;
        self
    }

    fn with_env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }

    fn set_document(&self, document: Value) {
        *self.document.lock().unwrap() = document;
    }

    fn push_ok(&self, payload: Value) {
        self.fetch_results.lock().unwrap().push_back(Ok(payload));
    }

    fn push_err(&self, error: PortalAccountError) {
        self.fetch_results.lock().unwrap().push_back(Err(error));
    }

    fn fetched(&self) -> Vec<(String, String)> {
        self.fetched.lock().unwrap().clone()
    }

    fn resolver_calls(&self) -> usize {
        self.resolver_calls.load(Ordering::SeqCst)
    }
}

impl PortalAccountSeams for FakeSeams {
    fn auth_document(&self, _profile: &Path) -> Result<Option<Value>, PortalAccountError> {
        Ok(Some(self.document.lock().unwrap().clone()))
    }

    fn resolve_access_token(
        &self,
        _profile: &Path,
        state: &Value,
        now: f64,
    ) -> Result<String, PortalAccountError> {
        self.resolver_calls.fetch_add(1, Ordering::SeqCst);
        held_connectors_token(state, None, now).ok_or_else(|| {
            PortalAccountError::auth_rejected("Hermes is not logged into Nous Portal.")
        })
    }

    fn fetch_account(
        &self,
        portal_base_url: &str,
        token: &str,
    ) -> Result<Value, PortalAccountError> {
        self.fetched
            .lock()
            .unwrap()
            .push((portal_base_url.to_owned(), token.to_owned()));
        self.fetch_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(PortalAccountError::retryable("unexpected fetch")))
    }

    fn guest_allowed(&self, _profile: &Path) -> bool {
        self.guest_allowed
    }

    fn env(&self, _profile: &Path, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
}

fn state_with_token(token: &str, portal: &str) -> Value {
    json!({
        "providers": {
            "nous": {
                "access_token": token,
                "portal_base_url": portal,
                "client_id": "hermes-cli",
            }
        }
    })
}

fn account_payload(
    allowed: bool,
    purchased_credits: f64,
    spend_cap_exceeded: Option<bool>,
) -> Value {
    let mut access = json!({
        "allowed": allowed,
        "paid_access": allowed,
        "reason": if allowed { "usable_credits" } else { "no_usable_credits" },
        "organisation_id": "org_123",
        "effective_at_ms": 123_456_789i64,
        "has_active_subscription": false,
        "active_subscription_is_paid": false,
        "subscription_credits_remaining": 12.25,
        "purchased_credits_remaining": purchased_credits,
        "total_usable_credits": 12.25 + purchased_credits,
    });
    if let Some(exceeded) = spend_cap_exceeded {
        access["member_spend_cap_exceeded"] = json!(exceeded);
        access["reason"] = json!("member_spend_cap_exceeded");
    }
    json!({
        "user": {"email": "alice@example.test", "privy_did": "did:privy:alice"},
        "organisation": {"id": "org_123", "slug": "acme", "name": "Acme"},
        "subscription": {
            "plan": "Tier 2",
            "tier": 2,
            "monthly_charge": 20.0,
            "current_period_end": "2026-05-01T00:00:00.000Z",
            "credits_remaining": 12.25,
            "rollover_credits": 3.5,
        },
        "paid_service_access": access,
        "account_tier": "named",
    })
}

#[test]
fn fresh_account_payload_normalization_and_cache_reuse() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token(
        "opaque-token",
        "https://portal.example.test",
    ));
    let mut payload = account_payload(true, 7.75, None);
    payload["managed_tools"] = json!(true);
    payload["tool_access"] =
        json!({"enabled": true, "coverage": {"firecrawl": true, "modal": "true"}});
    seams.push_ok(payload);
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::AccountApi);
    assert!(info.fresh);
    assert!(info.logged_in);
    assert_eq!(info.email.as_deref(), Some("alice@example.test"));
    assert_eq!(info.privy_did.as_deref(), Some("did:privy:alice"));
    assert_eq!(info.org_id.as_deref(), Some("org_123"));
    assert_eq!(info.org_slug.as_deref(), Some("acme"));
    assert_eq!(info.org_name.as_deref(), Some("Acme"));
    assert_eq!(info.paid_service_access, Some(true));
    assert!(info.is_paid());
    assert!(!info.is_free_tier());
    assert!(info.tool_gateway_entitled());
    assert!(info.tool_gateway_entitled_for("firecrawl"));
    assert!(info.tool_gateway_entitled_for("modal"));
    assert_eq!(
        info.tool_access.as_ref().unwrap().coverage.get("modal"),
        Some(&false)
    );
    assert!(info.managed_tools_rolled_out());
    let access = info.paid_service_access_info.as_ref().unwrap();
    assert_eq!(access.allowed, Some(true));
    assert_eq!(access.organisation_id.as_deref(), Some("org_123"));
    assert_eq!(access.effective_at_ms, Some(123_456_789));
    assert_eq!(access.subscription_credits_remaining, Some(12.25));
    assert_eq!(access.purchased_credits_remaining, Some(7.75));
    assert_eq!(access.total_usable_credits, Some(20.0));
    let subscription = info.subscription.as_ref().unwrap();
    assert_eq!(subscription.plan.as_deref(), Some("Tier 2"));
    assert_eq!(subscription.tier, Some(2));
    assert_eq!(subscription.monthly_charge, Some(20.0));
    assert_eq!(subscription.rollover_credits, Some(3.5));
    assert_eq!(info.credential_source.as_deref(), Some("auth_store"));
    assert_eq!(
        seams.fetched(),
        vec![(
            "https://portal.example.test".to_owned(),
            "opaque-token".to_owned()
        )]
    );

    // Cache hit for the same base + token within 60s, even without force_fresh.
    let cached =
        get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 30.0));
    assert_eq!(cached, info);
    assert_eq!(seams.fetched().len(), 1);
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, false, 30.0).is_some());
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, false, 60.0).is_none());
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 600.0).is_some());
}

#[test]
fn spend_cap_coercion_and_entitlement_copy() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token("opaque", "https://portal.example.test"));
    let mut payload = account_payload(false, 222_990.17, Some(true));
    payload["subscription"] = Value::Null;
    payload["paid_service_access"]["has_active_subscription"] = json!(false);
    payload["paid_service_access"]["member_spend_cap_usd"] = json!("500");
    payload["paid_service_access"]["member_spend_usd"] = json!("520.51");
    seams.push_ok(payload);
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.paid_service_access, Some(false));
    let access = info.paid_service_access_info.as_ref().unwrap();
    assert_eq!(access.member_spend_cap_exceeded, Some(true));
    assert_eq!(access.member_spend_cap_usd, Some(500.0));
    assert_eq!(access.member_spend_usd, Some(520.51));
    let message = format_nous_portal_entitlement_message(
        Some(&info),
        &EntitlementMessageOptions {
            capability: "Nous model access",
            ..EntitlementMessageOptions::default()
        },
    )
    .unwrap();
    assert!(message.contains("spend cap"), "{message}");
    assert!(message.contains("$500.00"), "{message}");
    assert!(message.contains("$520.51"), "{message}");
    assert!(message.contains("$222990.17"), "{message}");
    assert!(!message.contains("no active subscription"), "{message}");

    // Without cap/spend amounts the copy still names the spend cap, not "no active subscription".
    let access = NousPaidServiceAccessInfo {
        allowed: Some(false),
        member_spend_cap_exceeded: Some(true),
        purchased_credits_remaining: Some(100.0),
        ..NousPaidServiceAccessInfo::default()
    };
    let mut info_no_amounts = info.clone();
    info_no_amounts.paid_service_access_info = Some(access);
    let message = format_nous_portal_entitlement_message(
        Some(&info_no_amounts),
        &EntitlementMessageOptions {
            capability: "Nous model access",
            ..EntitlementMessageOptions::default()
        },
    )
    .unwrap();
    assert!(message.contains("spend cap"), "{message}");
    assert!(!message.contains("no active subscription"), "{message}");
    assert!(message.contains("$100.00"), "{message}");
}

#[test]
fn no_oauth_token_reports_inference_key_present() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(json!({
        "providers": {},
        "credential_pool": {"nous": [{
            "id": "infer",
            "label": "manual-nous",
            "auth_type": "api_key",
            "priority": 0,
            "access_token": "",
            "agent_key": "opaque-runtime-key",
            "agent_key_expires_at": "2099-01-01T00:00:00+00:00",
            "inference_base_url": "https://inference.example.test/v1"
        }]}
    }));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert!(!info.logged_in);
    assert_eq!(info.source, NousAccountInfoSource::InferenceKey);
    assert!(info.inference_credential_present);
    assert_eq!(info.credential_source.as_deref(), Some("pool:manual-nous"));
    assert_eq!(info.paid_service_access, None);
    assert_eq!(info.error.as_deref(), Some("portal_oauth_missing"));
    assert_eq!(
        info.inference_base_url.as_deref(),
        Some("https://inference.example.test/v1")
    );
    assert!(seams.fetched().is_empty());
}

#[test]
fn pool_oauth_entry_force_fresh_uses_account_api() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let token = jwt(json!({
        "sub": "user_123",
        "org_id": "org_123",
        "exp": (NOW as i64) + 900,
        "paid_access": false,
    }));
    let seams = FakeSeams::new(json!({
        "providers": {},
        "credential_pool": {"nous": [{
            "id": "oauth",
            "label": "dashboard device_code",
            "auth_type": "oauth",
            "priority": 0,
            "access_token": token,
            "refresh_token": "refresh-token",
            "portal_base_url": "https://portal.example.test",
            "inference_base_url": "https://inference.example.test/v1",
            "agent_key_expires_at": "2099-01-01T00:00:00+00:00",
            "expires_at": "2099-01-01T00:00:00+00:00"
        }]}
    }));
    seams.push_ok(account_payload(true, 3.0, None));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert!(info.logged_in);
    assert_eq!(info.source, NousAccountInfoSource::AccountApi);
    assert!(info.fresh);
    assert_eq!(info.paid_service_access, Some(true));
    assert_eq!(
        info.credential_source.as_deref(),
        Some("pool:dashboard device_code")
    );
    assert_eq!(
        seams.fetched(),
        vec![("https://portal.example.test".to_owned(), token.clone())]
    );

    // Without force_fresh a valid JWT pool row is a local snapshot (no probe).
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(json!({
        "providers": {},
        "credential_pool": {"nous": [{
            "id": "oauth",
            "label": "dashboard device_code",
            "auth_type": "oauth",
            "priority": 0,
            "access_token": token,
            "refresh_token": "refresh-token",
            "portal_base_url": "https://portal.example.test"
        }]}
    }));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::Jwt);
    assert_eq!(info.paid_service_access, Some(false));
    assert!(seams.fetched().is_empty());
}

#[test]
fn jwt_snapshot_claims_ttl_floor_and_force_fresh() {
    let token = jwt(json!({
        "sub": "user_1",
        "org_id": "org_1",
        "exp": 2_000.0,
        "paid_access": false,
        "tool_access": {"enabled": true, "coverage": {"firecrawl": true, "modal": "true"}},
        "managed_tools": true,
        "account_tier": "named",
        "policy_present": false,
    }));
    let state = json!({
        "access_token": token,
        "portal_base_url": "https://portal.example.test",
        "client_id": "hermes-cli",
        "account_tier": "named",
    });
    let info =
        info_from_valid_jwt(&token, &state, Some("https://portal.example.test"), 60, NOW).unwrap();
    assert_eq!(info.source, NousAccountInfoSource::Jwt);
    assert!(!info.fresh);
    assert_eq!(info.user_id.as_deref(), Some("user_1"));
    assert_eq!(info.org_id.as_deref(), Some("org_1"));
    assert_eq!(info.paid_service_access, Some(false));
    assert!(info.tool_gateway_entitled());
    assert!(info.tool_gateway_entitled_for("firecrawl"));
    assert!(!info.tool_gateway_entitled_for("modal"));
    assert!(info.managed_tools_rolled_out());
    assert_eq!(
        info.tool_access.as_ref().unwrap().coverage.get("modal"),
        Some(&false)
    );
    assert_eq!(info.expires_at, Some(2_000.0));
    assert!(info.raw_claims.is_some());

    // Within the 60s TTL floor the JWT is not a usable local snapshot.
    assert!(
        info_from_valid_jwt(&token, &state, None, 60, 1_950.0).is_none(),
        "exp <= now + ttl"
    );
    assert!(info_from_valid_jwt("opaque-token", &state, None, 60, NOW).is_none());

    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(json!({"providers": {"nous": state}}));
    let local =
        get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert_eq!(local.source, NousAccountInfoSource::Jwt);
    assert!(seams.fetched().is_empty());
    assert_eq!(seams.resolver_calls(), 0);

    seams.push_ok(account_payload(true, 5.0, None));
    let fresh = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(fresh.source, NousAccountInfoSource::AccountApi);
    assert_eq!(seams.fetched().len(), 1);
    assert_eq!(seams.resolver_calls(), 1);
}

#[test]
fn cached_snapshot_is_bound_to_the_login_and_ttl() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let token_a = jwt(json!({
        "sub": "user_a",
        "org_id": "org_a",
        "exp": 5_000.0,
        "jti": "t1",
    }));
    let seams = FakeSeams::new(state_with_token(&token_a, "https://portal.example.test"));
    seams.push_ok(account_payload(true, 5.0, None));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::AccountApi);
    assert_eq!(
        cached_nous_portal_account_info_at(profile.path(), &seams, false, 10.0),
        Some(info.clone())
    );
    assert_eq!(
        cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0),
        Some(info.clone())
    );

    // TTL expiry (identity still matches).
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, false, 60.0).is_none());
    assert_eq!(
        cached_nous_portal_account_info_at(profile.path(), &seams, true, 600.0),
        Some(info.clone())
    );

    // Another login never reads the cached snapshot, even any_age.
    seams.set_document(state_with_token("token-b", "https://portal.example.test"));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, false, 10.0).is_none());
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0).is_none());

    // Logged out too.
    seams.set_document(json!({"providers": {}}));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0).is_none());

    // A different portal base for the same user/org is a different identity.
    seams.set_document(state_with_token(&token_a, "https://portal.example.test"));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, false, 10.0).is_some());
    seams.set_document(state_with_token(&token_a, "https://other.portal.test"));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0).is_none());
}

#[test]
fn cached_snapshot_survives_token_refresh_but_not_account_or_org_switch() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let token = |sub: &str, org: &str, n: u32| {
        jwt(json!({
            "sub": sub,
            "org_id": org,
            "exp": 5_000.0,
            "jti": format!("t{n}"),
        }))
    };
    let seams = FakeSeams::new(state_with_token(
        &token("user_a", "org_a", 1),
        "https://portal.example.test",
    ));
    seams.push_ok(account_payload(true, 5.0, None));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::AccountApi);

    // Refreshed token for the same user + org keeps the snapshot readable.
    seams.set_document(state_with_token(
        &token("user_a", "org_a", 2),
        "https://portal.example.test",
    ));
    assert_eq!(
        cached_nous_portal_account_info_at(profile.path(), &seams, false, 10.0),
        Some(info.clone())
    );

    // Same user, other org.
    seams.set_document(state_with_token(
        &token("user_a", "org_b", 3),
        "https://portal.example.test",
    ));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0).is_none());

    // Other user, same org.
    seams.set_document(state_with_token(
        &token("user_b", "org_a", 4),
        "https://portal.example.test",
    ));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 10.0).is_none());
}

#[test]
fn guest_without_free_tier_and_failed_lookup_keep_anonymous_copy() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());

    // A guest without the welcome trial is not an account login: no token, no probe.
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "auth_method": "anonymous",
            "access_token": jwt(json!({"exp": 5_000.0, "account_tier": "anonymous"})),
            "welcome_claim": false,
            "portal_base_url": "https://portal.example.test"
        }}
    }));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::None);
    assert!(!info.logged_in);
    assert!(seams.fetched().is_empty());

    // With the trial active and `nous.guest: false`, the guest identity is hidden again.
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "auth_method": "anonymous",
            "access_token": jwt(json!({"exp": 5_000.0, "account_tier": "anonymous"})),
            "welcome_claim": true,
            "portal_base_url": "https://portal.example.test"
        }}
    }))
    .with_guest_allowed(false);
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::None);
    assert!(seams.fetched().is_empty());

    // A guest whose token is inside the refresh window falls through to the account API; when
    // that fails, the stored anonymous tier survives on the error snapshot.
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "auth_method": "anonymous",
            "access_token": jwt(json!({"exp": (NOW as i64) + 30, "account_tier": "anonymous"})),
            "welcome_claim": true,
            "account_tier": "anonymous",
            "portal_base_url": "http://127.0.0.1:9"
        }}
    }));
    seams.push_err(PortalAccountError::retryable("portal down"));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::Error);
    assert_eq!(info.error.as_deref(), Some("portal down"));
    assert_eq!(info.failure, Some(BillingLookupFailure::Retryable));
    assert!(info.logged_in);
    assert!(info.is_anonymous_tier());
    let message =
        format_nous_portal_entitlement_message(Some(&info), &EntitlementMessageOptions::default());
    assert_eq!(message.as_deref(), Some(FREE_TIER_NEEDS_ACCOUNT));
    let chat_message = format_nous_portal_entitlement_message(
        Some(&info),
        &EntitlementMessageOptions {
            in_chat: true,
            ..EntitlementMessageOptions::default()
        },
    );
    assert_eq!(chat_message.as_deref(), Some(FREE_TIER_NEEDS_ACCOUNT_CHAT));
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 0.0).is_none());

    // Anonymous tier comparison is case- and whitespace-insensitive.
    let mut anonymous = info.clone();
    anonymous.account_tier = Some(" Anonymous ".to_owned());
    assert!(anonymous.is_anonymous_tier());
    assert_eq!(
        format_nous_portal_entitlement_message(
            Some(&anonymous),
            &EntitlementMessageOptions::default()
        )
        .as_deref(),
        Some(FREE_TIER_NEEDS_ACCOUNT)
    );
}

#[test]
fn lookup_error_snapshots_are_not_cached_and_build_error_copy() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token(
        "opaque-token",
        "https://portal.example.test",
    ));
    seams.push_err(PortalAccountError::http(403, "HTTP Error 403: Forbidden"));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::Error);
    assert_eq!(info.failure, Some(BillingLookupFailure::AuthRejected));
    assert!(info.logged_in);
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 0.0).is_none());

    // Error copy names the lookup failure, refresh hint and billing URL.
    let mut lookup_failure = info.clone();
    lookup_failure.paid_service_access = None;
    let message = format_nous_portal_entitlement_message(
        Some(&lookup_failure),
        &EntitlementMessageOptions {
            capability: "managed web tools",
            ..EntitlementMessageOptions::default()
        },
    )
    .unwrap();
    assert!(
        message.starts_with(
            "Hermes could not verify your Nous Portal paid access, so managed web tools is unavailable."
        ),
        "{message}"
    );
    assert!(
        message.contains("Account lookup failed: HTTP Error 403: Forbidden."),
        "{message}"
    );
    assert!(
        message.contains("Run `hermes model` to refresh your session."),
        "{message}"
    );
    assert!(
        message.contains("Check billing at https://portal.example.test/billing."),
        "{message}"
    );
    let no_hint = format_nous_portal_entitlement_message(
        Some(&lookup_failure),
        &EntitlementMessageOptions {
            capability: "managed web tools",
            include_refresh_hint: false,
            ..EntitlementMessageOptions::default()
        },
    )
    .unwrap();
    assert!(!no_hint.contains("Run `hermes model` to refresh your session."));

    // An `{"error": "..."}` payload becomes an error snapshot with raw_account and retryable failure.
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token(
        "opaque-token",
        "https://portal.example.test",
    ));
    seams.push_ok(json!({"error": "account_missing"}));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.source, NousAccountInfoSource::Error);
    assert_eq!(info.error.as_deref(), Some("account_missing"));
    assert_eq!(info.failure, Some(BillingLookupFailure::Retryable));
    assert_eq!(
        info.raw_account.as_ref().unwrap()["error"],
        "account_missing"
    );
    assert!(cached_nous_portal_account_info_at(profile.path(), &seams, true, 0.0).is_none());

    // Empty payloads map to empty_account_response.
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token(
        "opaque-token",
        "https://portal.example.test",
    ));
    seams.push_ok(json!({}));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(info.error.as_deref(), Some("empty_account_response"));
    assert_eq!(info.failure, Some(BillingLookupFailure::Retryable));
}

fn account_info_with_paid(paid: Option<bool>) -> NousPortalAccountInfo {
    NousPortalAccountInfo {
        logged_in: true,
        source: NousAccountInfoSource::AccountApi,
        fresh: true,
        paid_service_access: paid,
        portal_base_url: Some("https://portal.example.test".to_owned()),
        ..NousPortalAccountInfo::default()
    }
}

#[test]
fn entitlement_message_matrix() {
    let default = EntitlementMessageOptions {
        capability: "managed web tools",
        ..EntitlementMessageOptions::default()
    };

    // No snapshot at all.
    let message = format_nous_portal_entitlement_message(None, &default).unwrap();
    assert!(
        message.starts_with(
            "Hermes could not verify your Nous Portal entitlement, so managed web tools is unavailable."
        ),
        "{message}"
    );
    assert!(message.contains("https://portal.nousresearch.com/billing"));

    // Logged out with / without an inference credential.
    let mut info = NousPortalAccountInfo::default();
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(
        message.starts_with("Log in to Nous Portal to use managed web tools"),
        "{message}"
    );
    info.inference_credential_present = true;
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(
        message.starts_with("Nous inference credentials are configured, but Hermes cannot verify"),
        "{message}"
    );
    assert!(message.contains("https://portal.nousresearch.com/billing"));

    // Paid or live tool-pool access entitles.
    assert!(
        format_nous_portal_entitlement_message(Some(&account_info_with_paid(Some(true))), &default)
            .is_none()
    );
    let mut pool = account_info_with_paid(Some(false));
    pool.tool_access = Some(hermes_providers::nous_account::NousToolAccessInfo {
        enabled: true,
        coverage: BTreeMap::from([("firecrawl".to_owned(), true)]),
    });
    assert!(format_nous_portal_entitlement_message(Some(&pool), &default).is_none());
    let scoped = EntitlementMessageOptions {
        coverage_category: Some("modal"),
        ..default.clone()
    };
    let message = format_nous_portal_entitlement_message(Some(&pool), &scoped).unwrap();
    assert!(
        message.starts_with(
            "managed web tools isn't included with your current Nous Portal access. Add credits or a subscription to enable it at https://portal.example.test/billing."
        ),
        "{message}"
    );
    let covered = EntitlementMessageOptions {
        coverage_category: Some("firecrawl"),
        ..default.clone()
    };
    assert!(format_nous_portal_entitlement_message(Some(&pool), &covered).is_none());

    // account_missing.
    let mut info = account_info_with_paid(Some(false));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        reason: Some("account_missing".to_owned()),
        ..NousPaidServiceAccessInfo::default()
    });
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(
        message.starts_with("Hermes could not find a Nous Portal account or organisation"),
        "{message}"
    );

    // Exhausted paid subscription with credit detail; fresh snapshots omit the refresh hint.
    let mut info = account_info_with_paid(Some(false));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        reason: Some("no_usable_credits".to_owned()),
        has_active_subscription: Some(true),
        active_subscription_is_paid: Some(true),
        subscription_credits_remaining: Some(0.0),
        purchased_credits_remaining: Some(0.0),
        total_usable_credits: Some(0.0),
        ..NousPaidServiceAccessInfo::default()
    });
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(message.starts_with("Your Nous Portal credits are exhausted (usable $0.00, subscription $0.00, purchased $0.00), so managed web tools is unavailable."), "{message}");
    assert!(!message.contains("If you recently bought credits"));
    info.fresh = false;
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(
        message.contains("If you recently bought credits, run `hermes model` to refresh Hermes.")
    );

    // Plan doesn't include paid access.
    let mut info = account_info_with_paid(Some(false));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        has_active_subscription: Some(true),
        active_subscription_is_paid: Some(false),
        ..NousPaidServiceAccessInfo::default()
    });
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(
        message.starts_with("Your current Nous Portal plan does not include paid service access"),
        "{message}"
    );

    // No active subscription.
    let mut info = account_info_with_paid(Some(false));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        has_active_subscription: Some(false),
        purchased_credits_remaining: Some(0.0),
        ..NousPaidServiceAccessInfo::default()
    });
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(message.starts_with("Your Nous Portal account has no active subscription or usable credits (purchased $0.00), so managed web tools is unavailable."), "{message}");

    // Unknown subscription state.
    let mut info = account_info_with_paid(Some(false));
    info.paid_service_access_info = None;
    let message = format_nous_portal_entitlement_message(Some(&info), &default).unwrap();
    assert!(message.starts_with("Your Nous Portal account has no usable paid credits, so managed web tools is unavailable."), "{message}");

    // account_missing with a non-entitled account.
    let mut info = account_info_with_paid(Some(true));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        reason: Some("account_missing".to_owned()),
        ..NousPaidServiceAccessInfo::default()
    });
    assert!(format_nous_portal_entitlement_message(Some(&info), &default).is_none());
}

#[test]
fn billing_and_topup_urls_match_portal_paths() {
    let none = NousPortalAccountInfo::default();
    assert_eq!(
        nous_portal_billing_url(None),
        "https://portal.nousresearch.com/billing"
    );
    assert_eq!(
        nous_portal_topup_url(None),
        "https://portal.nousresearch.com/billing?topup=open"
    );
    assert_eq!(none.portal_base_url, None);
    let mut info = NousPortalAccountInfo {
        portal_base_url: Some("https://portal.example.test/".to_owned()),
        org_slug: Some("acme org".to_owned()),
        ..NousPortalAccountInfo::default()
    };
    assert_eq!(
        nous_portal_billing_url(Some(&info)),
        "https://portal.example.test/billing"
    );
    assert_eq!(
        nous_portal_topup_url(Some(&info)),
        "https://portal.example.test/orgs/acme%20org/billing?topup=open"
    );
    info.org_slug = Some("   ".to_owned());
    assert_eq!(
        nous_portal_topup_url(Some(&info)),
        "https://portal.example.test/billing?topup=open"
    );
    info.portal_base_url = Some("   ".to_owned());
    assert_eq!(
        nous_portal_billing_url(Some(&info)),
        "https://portal.nousresearch.com/billing"
    );
}

fn window_info(
    gauges_used_bp: i64,
    paused: Option<&str>,
    keep_going: Option<bool>,
) -> NousUsageWindowInfo {
    let now_ms = (NOW * 1000.0) as i64;
    let gauges = json!([
        {"id": "day", "scope": "all", "label": "Today", "used_bp": gauges_used_bp, "resets_at_ms": now_ms + 3_600_000},
        {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": now_ms + 86_400_000},
        {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000},
    ]);
    info_from_account_payload(
        &json!({
            "subscription": {"plan": "Window Plan"},
            "paid_service_access": {
                "allowed": true,
                "paid_access": true,
                "has_active_subscription": true,
                "active_subscription_is_paid": true,
                "purchased_credits_remaining": 5.0
            },
            "usage_window": {
                "gauges": gauges,
                "featured_model_ids": ["vendor/top", "vendor/top", ""],
                "paused_reason": paused,
                "keep_going_on_credits": keep_going,
                "auto_top_up_enabled": false,
            }
        }),
        &json!({"access_token": "token"}),
        Some("https://portal.example.test"),
    )
    .usage_window
    .unwrap()
}

#[test]
fn usage_window_block_guidance_matrix() {
    // No / partial / top-tier-only window is treated as absent.
    let mut info = account_info_with_paid(Some(true));
    assert!(format_usage_window_block_guidance(Some(&info)).is_none());
    assert!(format_usage_window_block_guidance(None).is_none());
    info.usage_window = Some(NousUsageWindowInfo::default());
    assert!(format_usage_window_block_guidance(Some(&info)).is_none());
    let top_only = info_from_account_payload(
        &json!({
            "usage_window": {"gauges": [
                {"id": "top_tier", "scope": "top_tier", "label": "Large models", "used_bp": 100}
            ]}
        }),
        &json!({}),
        None,
    );
    assert!(format_usage_window_block_guidance(Some(&top_only)).is_none());

    info.usage_window = Some(window_info(7_600, Some("payment_past_due"), Some(false)));
    info.paid_service_access_info = Some(NousPaidServiceAccessInfo {
        purchased_credits_remaining: Some(5.0),
        ..NousPaidServiceAccessInfo::default()
    });
    let guidance = format_usage_window_block_guidance(Some(&info)).unwrap();
    assert_eq!(
        guidance,
        "Update your card to restore included usage, or add credits to keep going now: https://portal.example.test/billing"
    );

    info.usage_window = Some(window_info(7_600, Some("unknown"), None));
    let guidance = format_usage_window_block_guidance(Some(&info)).unwrap();
    assert_eq!(
        guidance,
        "Included usage is paused, or add credits to keep going now: https://portal.example.test/billing"
    );

    // Keep going off with a balance: point at the setting, never at topup=open.
    info.usage_window = Some(window_info(7_600, None, Some(false)));
    let guidance = format_usage_window_block_guidance(Some(&info)).unwrap();
    assert_eq!(
        guidance,
        "Turn on Keep going in /billing topup to use your credits now: https://portal.example.test/billing"
    );
    assert!(!guidance.contains("topup=open"));

    // Keep going off with no/unknown balance requires both steps.
    for purchased in [0.0, -1.0] {
        let mut no_balance = info.clone();
        no_balance.paid_service_access_info = Some(NousPaidServiceAccessInfo {
            purchased_credits_remaining: Some(purchased),
            ..NousPaidServiceAccessInfo::default()
        });
        let guidance = format_usage_window_block_guidance(Some(&no_balance)).unwrap();
        assert_eq!(
            guidance,
            "Add credits and turn on Keep going in /billing topup to keep going now: https://portal.example.test/billing"
        );
    }
    let mut unknown_balance = info.clone();
    unknown_balance.paid_service_access_info = None;
    assert_eq!(
        format_usage_window_block_guidance(Some(&unknown_balance)).unwrap(),
        "Add credits and turn on Keep going in /billing topup to keep going now: https://portal.example.test/billing"
    );

    // Keep going on/unknown with a balance: add credits via top-up URL; auto top-up off adds nudge.
    for keep_going in [Some(true), None] {
        info.usage_window = Some(window_info(7_600, None, keep_going));
        let guidance = format_usage_window_block_guidance(Some(&info)).unwrap();
        assert_eq!(
            guidance,
            "Add credits to keep going now: https://portal.example.test/billing?topup=open\nTurn on auto top-up in the same place so this doesn't stop you next time."
        );
    }
    info.usage_window = Some(
        info.usage_window
            .clone()
            .map(|window| NousUsageWindowInfo {
                auto_top_up_enabled: Some(true),
                ..window
            })
            .unwrap(),
    );
    let guidance = format_usage_window_block_guidance(Some(&info)).unwrap();
    assert_eq!(
        guidance,
        "Add credits to keep going now: https://portal.example.test/billing?topup=open"
    );
}

#[test]
fn stored_token_account_info_never_refreshes_and_skips_expiring_or_hidden_guests() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "access_token": "stored-token",
            "portal_base_url": "https://portal.example.test",
            "expires_at": "2099-01-01T00:00:00+00:00"
        }}
    }));
    seams.push_ok(account_payload(true, 5.0, None));
    let info =
        stored_token_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0)).unwrap();
    assert_eq!(info.source, NousAccountInfoSource::AccountApi);
    assert_eq!(seams.resolver_calls(), 0);
    assert_eq!(seams.fetched().len(), 1);

    // Inside the 60s refresh skew (or without a readable expiry), no read happens.
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "access_token": "stored-token",
            "expires_at": "1970-01-01T00:16:50+00:00"
        }}
    }));
    assert!(
        stored_token_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0)).is_none()
    );
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {"access_token": "stored-token"}}
    }));
    assert!(
        stored_token_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0)).is_none()
    );

    // Signed-out guest without inference is None even with a connectors token.
    let seams = FakeSeams::new(json!({
        "providers": {"nous": {
            "auth_method": "anonymous",
            "access_token": "",
            "connectors_token": {"access_token": "guest-connectors", "expires_at": "2099-01-01T00:00:00+00:00"},
            "welcome_claim": false
        }}
    }));
    assert!(
        stored_token_account_info_with(profile.path(), &seams, &options(false, NOW, 0.0)).is_none()
    );
}

#[test]
fn held_connectors_token_prefers_live_and_guards_skew() {
    let state = json!({
        "auth_method": "anonymous",
        "access_token": "guest-expiring",
        "expires_at": "1970-01-01T00:16:40+00:00",
        "connectors_token": {
            "access_token": "guest-live",
            "expires_at": "2099-01-01T00:00:00+00:00"
        }
    });
    assert_eq!(
        held_connectors_token(&state, Some(60.0), NOW).as_deref(),
        Some("guest-live")
    );
    assert_eq!(
        held_connectors_token(&state, None, NOW).as_deref(),
        Some("guest-live")
    );
    let state = json!({
        "auth_method": "anonymous",
        "access_token": "guest-inference",
        "expires_at": "2099-01-01T00:00:00+00:00",
        "connectors_token": {"access_token": "guest-connectors"}
    });
    assert_eq!(
        held_connectors_token(&state, Some(60.0), NOW).as_deref(),
        Some("guest-inference")
    );
    let state =
        json!({"access_token": "non-guest", "connectors_token": {"access_token": "ignored"}});
    assert_eq!(held_connectors_token(&state, Some(60.0), NOW), None);
    assert_eq!(
        held_connectors_token(&state, None, NOW).as_deref(),
        Some("non-guest")
    );
    assert!(held_connectors_token(&json!({}), None, NOW).is_none());
}

#[test]
fn account_identity_uses_jwt_user_org_or_token_hash() {
    let token = jwt(json!({"sub": "user_a", "org_id": "org_a"}));
    assert_eq!(
        account_identity(&token, Some("https://portal.example.test")),
        "https://portal.example.test:jwt:user_a:org_a"
    );
    let opaque = "opaque-token";
    let expected_hash = {
        use sha2::{Digest, Sha256};
        Sha256::digest(opaque.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    assert_eq!(
        account_identity(opaque, Some("https://portal.example.test")),
        format!("https://portal.example.test:{expected_hash}")
    );
    // A JWT missing org_id falls back to the token hash.
    let partial = jwt(json!({"sub": "user_a"}));
    assert!(account_identity(&partial, None).ends_with(&format!(":{}", {
        use sha2::{Digest, Sha256};
        Sha256::digest(partial.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    })));
}

#[test]
fn picker_usage_from_normalized_account_and_warm_cache_refetch() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let token = jwt(json!({"sub": "user_a", "org_id": "org_a", "exp": 5_000.0}));
    let window_payload = json!({
        "subscription": {"plan": "Window Plan"},
        "paid_service_access": {
            "allowed": true,
            "paid_access": true,
            "has_active_subscription": true,
            "active_subscription_is_paid": true,
            "purchased_credits_remaining": 5.0
        },
        "usage_window": {
            "gauges": [
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 10000, "resets_at_ms": (NOW as i64 + 3_600) * 1000},
                {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": (NOW as i64 + 86_400) * 1000}
            ],
            "featured_model_ids": ["vendor/top"],
            "keep_going_on_credits": true
        }
    });
    let seams = FakeSeams::new(state_with_token(&token, "https://portal.example.test"));
    seams.push_ok(window_payload.clone());
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    let usage = PickerUsage::from_portal_account(Some(&info)).unwrap();
    assert_eq!(usage.plan.as_deref(), Some("Window Plan"));
    assert_eq!(usage.gauges.len(), 2);
    assert_eq!(usage.gauges[0].label, "day");
    assert_eq!(usage.gauges[0].used_fraction(), 1.0);
    assert_eq!(usage.featured_model_ids, ["vendor/top"]);
    assert_eq!(usage.credits_pay, Some(true));
    assert!(!usage.blocks("vendor/paid"));
    assert!(PickerUsage::from_portal_account(None).is_none());
    let mut logged_out = info.clone();
    logged_out.logged_in = false;
    assert!(PickerUsage::from_portal_account(Some(&logged_out)).is_none());
    let mut no_window = info.clone();
    no_window.usage_window = None;
    assert!(PickerUsage::from_portal_account(Some(&no_window)).is_none());

    // Warm picker past TTL refetches a known window plan (forcing the fetch even for a JWT).
    seams.push_ok(window_payload);
    let warmed = nous_picker_usage_with(
        profile.path(),
        true,
        false,
        (NOW as i64) * 1000,
        &seams,
        &options(false, NOW, 61.0),
    )
    .unwrap();
    assert_eq!(warmed.plan.as_deref(), Some("Window Plan"));
    assert_eq!(seams.fetched().len(), 2);

    // Non-window account: warm never forces a fetch; the stale JWT snapshot is not plan chrome.
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token(&token, "https://portal.example.test"));
    seams.push_ok(json!({
        "subscription": {"plan": "Credit Plan"},
        "paid_service_access": {
            "allowed": true,
            "paid_access": true,
            "has_active_subscription": true,
            "active_subscription_is_paid": true,
            "purchased_credits_remaining": 5.0
        }
    }));
    let credit =
        get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert!(PickerUsage::from_portal_account(Some(&credit)).is_none());
    assert_eq!(seams.fetched().len(), 1);
    assert!(
        nous_picker_usage_with(
            profile.path(),
            true,
            false,
            (NOW as i64) * 1000,
            &seams,
            &options(false, NOW, 61.0),
        )
        .is_none()
    );
    assert_eq!(seams.fetched().len(), 1);
}

#[test]
fn portal_base_env_override_wins_and_trims() {
    let profile = tempdir().unwrap();
    reset_nous_portal_account_info_cache(profile.path());
    let seams = FakeSeams::new(state_with_token("opaque", "https://ignored.example.test"))
        .with_env("HERMES_PORTAL_BASE_URL", " https://env.portal.test/ ");
    seams.push_ok(account_payload(true, 1.0, None));
    let info = get_nous_portal_account_info_with(profile.path(), &seams, &options(true, NOW, 0.0));
    assert_eq!(
        info.portal_base_url.as_deref(),
        Some("https://env.portal.test")
    );
    assert_eq!(
        seams.fetched(),
        vec![("https://env.portal.test".to_owned(), "opaque".to_owned())]
    );
}

#[test]
fn policy_notice_reads_stored_jwt_claim() {
    let profile = tempdir().unwrap();
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {"nous": {
                "access_token": jwt(json!({"exp": 5_000.0, "policy_present": true}))
            }}
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        nous_policy_notice(profile.path(), true)
            .contains("Your organization restricts which models are available")
    );
    assert_eq!(nous_policy_notice(profile.path(), false), "");
    std::fs::write(
        profile.path().join("auth.json"),
        json!({"providers": {"nous": {"access_token": "opaque"}}}).to_string(),
    )
    .unwrap();
    assert_eq!(nous_policy_notice(profile.path(), true), "");
}
