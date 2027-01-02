//! Shared dollar-denominated usage model for `/usage` and `/billing` (`agent/billing_usage.py`
//! plus the TUI billing serializer in `tui_gateway/billing_view.py`).
//!
//! Terminal and wire surfaces show dollars, never "credits": the plan allowance and top-up
//! dollars stay two separate bars. The source is the normalized [`NousPortalAccountInfo`]
//! snapshot (`paid_service_access_info` USD floats plus `subscription.monthly_credits` and
//! `current_period_end`). Fail-open: missing/non-finite fields degrade to fewer bars and a
//! logged-out/unreachable portal yields `available = false`.

use chrono::Datelike;
use serde_json::{Value, json};

use crate::nous_account::NousPortalAccountInfo;

/// Below this TOTAL spendable ($) a paid account is flagged `low`.
pub const LOW_BALANCE_THRESHOLD_USD: f64 = 5.0;

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite())
}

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

/// `$X,XXX.YY` for display. `None` -> `$0.00` (callers gate on presence).
pub fn format_usd(value: Option<f64>) -> String {
    let value = value.unwrap_or(0.0);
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

/// ISO date/timestamp -> `Jul 24, 2026`; unparseable input is returned unchanged.
pub fn format_renews(value: Option<&str>) -> Option<String> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    let iso = if let Some(stripped) = text.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        text.to_owned()
    };
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&iso) {
        return Some(format!(
            "{} {}, {}",
            parsed.format("%b"),
            parsed.day(),
            parsed.year()
        ));
    }
    if let Ok(parsed) =
        chrono::NaiveDate::parse_from_str(text.get(..10).unwrap_or(text), "%Y-%m-%d")
    {
        return Some(format!(
            "{} {}, {}",
            parsed.format("%b"),
            parsed.day(),
            parsed.year()
        ));
    }
    Some(text.to_owned())
}

/// One bar: `spent` of `total` plus remaining. `plan` shows `% used`; `topup` has no
/// denominator (`spent` is 0 and `total == remaining` so it renders full).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageBar {
    pub kind: &'static str,
    pub remaining_usd: f64,
    pub total_usd: f64,
    pub spent_usd: f64,
}

impl UsageBar {
    pub fn pct_used(&self) -> Option<i64> {
        if self.kind != "plan" || self.total_usd <= 0.0 {
            return None;
        }
        Some(round_half_even(self.spent_usd / self.total_usd * 100.0).clamp(0.0, 100.0) as i64)
    }

    pub fn fill_fraction(&self) -> f64 {
        if self.total_usd > 0.0 {
            (self.remaining_usd / self.total_usd).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Dollar usage model shared by `/usage` and `/billing`; `status` is `free`, `low`, `healthy`
/// or `depleted`.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageModel {
    pub available: bool,
    pub status: &'static str,
    pub plan_name: Option<String>,
    pub renews_at: Option<String>,
    pub renews_display: Option<String>,
    pub subscription_remaining_usd: Option<f64>,
    pub topup_remaining_usd: Option<f64>,
    pub total_spendable_usd: Option<f64>,
    pub plan_bar: Option<UsageBar>,
    pub topup_bar: Option<UsageBar>,
}

impl Default for UsageModel {
    fn default() -> Self {
        Self {
            available: false,
            status: "free",
            plan_name: None,
            renews_at: None,
            renews_display: None,
            subscription_remaining_usd: None,
            topup_remaining_usd: None,
            total_spendable_usd: None,
            plan_bar: None,
            topup_bar: None,
        }
    }
}

impl UsageModel {
    pub fn has_topup(&self) -> bool {
        self.topup_remaining_usd.is_some_and(|value| value > 0.0)
    }
}

/// Build a [`UsageModel`] from a normalized Portal account snapshot. Never panics.
pub fn usage_model_from_account(account: Option<&NousPortalAccountInfo>) -> UsageModel {
    let Some(info) = account else {
        return UsageModel::default();
    };
    if !info.logged_in {
        return UsageModel::default();
    }
    if info
        .usage_window
        .as_ref()
        .is_some_and(|window| window.is_complete_window())
    {
        return UsageModel::default();
    }
    let access = info.paid_service_access_info.as_ref();
    let subscription = info.subscription.as_ref();
    let sub_remaining = finite(access.and_then(|access| access.subscription_credits_remaining));
    let topup_remaining = finite(access.and_then(|access| access.purchased_credits_remaining));
    let total_usable = finite(access.and_then(|access| access.total_usable_credits));
    let plan_name = subscription
        .and_then(|subscription| subscription.plan.as_deref())
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned);
    let renews_at = subscription.and_then(|subscription| subscription.current_period_end.clone());
    let monthly = finite(subscription.and_then(|subscription| subscription.monthly_credits));
    let has_subscription = plan_name.is_some() || monthly.is_some_and(|monthly| monthly > 0.0);
    let has_topup = topup_remaining.is_some_and(|topup| topup > 0.0);
    let parts: Vec<f64> = [sub_remaining, topup_remaining]
        .into_iter()
        .flatten()
        .collect();
    let total_spendable = total_usable.or_else(|| {
        if parts.is_empty() {
            None
        } else {
            Some(parts.iter().sum())
        }
    });
    let status = if info.paid_service_access == Some(false) {
        "depleted"
    } else if !has_subscription && !has_topup {
        "free"
    } else if total_spendable.is_some_and(|total| total < LOW_BALANCE_THRESHOLD_USD) {
        "low"
    } else {
        "healthy"
    };
    let plan_bar = match (monthly, sub_remaining) {
        (Some(monthly), Some(remaining)) if monthly > 0.0 => Some(UsageBar {
            kind: "plan",
            remaining_usd: remaining.clamp(0.0, monthly),
            total_usd: monthly,
            spent_usd: (monthly - remaining).max(0.0),
        }),
        _ => None,
    };
    let topup_bar = topup_remaining
        .filter(|value| *value > 0.0)
        .map(|topup| UsageBar {
            kind: "topup",
            remaining_usd: topup,
            total_usd: topup,
            spent_usd: 0.0,
        });
    UsageModel {
        available: true,
        status,
        plan_name,
        renews_display: format_renews(renews_at.as_deref()),
        renews_at,
        subscription_remaining_usd: sub_remaining,
        topup_remaining_usd: topup_remaining,
        total_spendable_usd: total_spendable,
        plan_bar,
        topup_bar,
    }
}

fn usage_bar_json(bar: Option<&UsageBar>) -> Value {
    let Some(bar) = bar else {
        return Value::Null;
    };
    json!({
        "kind": bar.kind,
        "remaining_display": format_usd(Some(bar.remaining_usd)),
        "total_display": format_usd(Some(bar.total_usd)),
        "spent_display": format_usd(Some(bar.spent_usd)),
        "pct_used": bar.pct_used(),
        "fill_fraction": bar.fill_fraction(),
    })
}

/// Serialize a [`UsageModel`] for the RPC wire (`_serialize_usage_model`): money is formatted
/// for display while the structured numbers stay on the model.
pub fn usage_model_json(model: &UsageModel) -> Value {
    if !model.available {
        return json!({"ok": true, "available": false});
    }
    json!({
        "ok": true,
        "available": true,
        "status": model.status,
        "plan_name": model.plan_name,
        "renews_at": model.renews_at,
        "renews_display": model.renews_display,
        "subscription_remaining_display": model.subscription_remaining_usd.map(|value| format_usd(Some(value))),
        "topup_remaining_display": model.topup_remaining_usd.map(|value| format_usd(Some(value))),
        "total_spendable_display": model.total_spendable_usd.map(|value| format_usd(Some(value))),
        "has_topup": model.has_topup(),
        "plan_bar": usage_bar_json(model.plan_bar.as_ref()),
        "topup_bar": usage_bar_json(model.topup_bar.as_ref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nous_account::{NousPaidServiceAccessInfo, NousPortalSubscriptionInfo};

    fn account(
        paid: Option<bool>,
        plan: Option<&str>,
        monthly: Option<f64>,
        remaining: Option<f64>,
        topup: Option<f64>,
        total: Option<f64>,
    ) -> NousPortalAccountInfo {
        NousPortalAccountInfo {
            logged_in: true,
            paid_service_access: paid,
            subscription: plan.map(|plan| NousPortalSubscriptionInfo {
                plan: Some(plan.to_owned()),
                monthly_credits: monthly,
                current_period_end: Some("2026-07-01".to_owned()),
                ..NousPortalSubscriptionInfo::default()
            }),
            paid_service_access_info: Some(NousPaidServiceAccessInfo {
                subscription_credits_remaining: remaining,
                purchased_credits_remaining: topup,
                total_usable_credits: total,
                ..NousPaidServiceAccessInfo::default()
            }),
            ..NousPortalAccountInfo::default()
        }
    }

    #[test]
    fn status_classification_matches_upstream_boundaries() {
        let free = usage_model_from_account(Some(&account(None, None, None, None, None, None)));
        assert!(free.available);
        assert_eq!(free.status, "free");

        let depleted = usage_model_from_account(Some(&account(
            Some(false),
            Some("Plus"),
            Some(20.0),
            Some(0.0),
            None,
            Some(0.0),
        )));
        assert_eq!(depleted.status, "depleted");

        let healthy = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(20.0),
            Some(14.0),
            None,
            Some(14.0),
        )));
        assert_eq!(healthy.status, "healthy");

        let low = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(20.0),
            Some(3.4),
            None,
            Some(3.4),
        )));
        assert_eq!(low.status, "low");

        let boundary = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(20.0),
            Some(5.0),
            None,
            Some(5.0),
        )));
        assert_eq!(boundary.status, "healthy");

        let topup_only = usage_model_from_account(Some(&account(
            Some(true),
            None,
            None,
            None,
            Some(30.0),
            Some(30.0),
        )));
        assert_eq!(topup_only.status, "healthy");
        assert!(topup_only.has_topup());
    }

    #[test]
    fn plan_and_topup_bars_follow_upstream_math() {
        let model = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(20.0),
            Some(14.0),
            Some(12.0),
            Some(26.0),
        )));
        let plan = model.plan_bar.as_ref().unwrap();
        assert_eq!((plan.remaining_usd, plan.total_usd), (14.0, 20.0));
        assert_eq!(plan.pct_used(), Some(30));
        assert!((plan.spent_usd - 6.0).abs() < 1e-9);
        let topup = model.topup_bar.as_ref().unwrap();
        assert_eq!(topup.kind, "topup");
        assert_eq!(topup.remaining_usd, 12.0);
        assert_eq!(topup.fill_fraction(), 1.0);
        assert_eq!(topup.pct_used(), None);
        assert_eq!(model.total_spendable_usd, Some(26.0));
        assert_eq!(model.renews_display.as_deref(), Some("Jul 1, 2026"));
        assert_eq!(format_usd(Some(1234.5)), "$1,234.50");
        assert_eq!(format_usd(None), "$0.00");
    }

    #[test]
    fn non_finite_values_degrade_and_logged_out_or_window_is_unavailable() {
        let degraded = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(f64::NAN),
            Some(f64::NAN),
            Some(5.0),
            None,
        )));
        assert!(degraded.available);
        assert!(degraded.plan_bar.is_none());
        assert!(degraded.topup_bar.is_some());

        let mut logged_out = account(Some(true), Some("Plus"), Some(20.0), Some(10.0), None, None);
        logged_out.logged_in = false;
        assert!(!usage_model_from_account(Some(&logged_out)).available);
        assert!(!usage_model_from_account(None).available);

        let mut window = account(Some(true), Some("Plus"), Some(20.0), Some(10.0), None, None);
        window.usage_window = Some(crate::nous_account::NousUsageWindowInfo {
            gauges: Some(vec![
                crate::usage_gauges::WindowGauge {
                    id: "day".to_owned(),
                    scope: "all".to_owned(),
                    label: "Today".to_owned(),
                    used_bp: 100,
                    resets_at_ms: None,
                },
                crate::usage_gauges::WindowGauge {
                    id: "top".to_owned(),
                    scope: "top_tier".to_owned(),
                    label: "Large".to_owned(),
                    used_bp: 100,
                    resets_at_ms: None,
                },
            ]),
            ..crate::nous_account::NousUsageWindowInfo::default()
        });
        assert!(!usage_model_from_account(Some(&window)).available);
    }

    #[test]
    fn renews_formatting_and_wire_json_match_upstream_contracts() {
        assert_eq!(
            format_renews(Some("2026-07-01T05:21:54.000Z")).as_deref(),
            Some("Jul 1, 2026")
        );
        assert_eq!(
            format_renews(Some("2026-07-01")).as_deref(),
            Some("Jul 1, 2026")
        );
        assert_eq!(
            format_renews(Some("not-a-date")).as_deref(),
            Some("not-a-date")
        );
        assert_eq!(format_renews(Some(" ")), None);

        let model = usage_model_from_account(Some(&account(
            Some(true),
            Some("Plus"),
            Some(20.0),
            Some(14.0),
            Some(12.0),
            Some(26.0),
        )));
        let wire = usage_model_json(&model);
        assert_eq!(wire["ok"], true);
        assert_eq!(wire["available"], true);
        assert_eq!(wire["plan_name"], "Plus");
        assert_eq!(wire["renews_display"], "Jul 1, 2026");
        assert_eq!(wire["subscription_remaining_display"], "$14.00");
        assert_eq!(wire["topup_remaining_display"], "$12.00");
        assert_eq!(wire["total_spendable_display"], "$26.00");
        assert_eq!(wire["has_topup"], true);
        assert_eq!(wire["plan_bar"]["pct_used"], 30);
        assert_eq!(wire["topup_bar"]["fill_fraction"], 1.0);
        assert_eq!(
            usage_model_json(&UsageModel::default()),
            json!({"ok": true, "available": false})
        );
    }
}
