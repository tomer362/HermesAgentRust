//! Plan-usage chrome for model pickers (`hermes_cli/model_picker_usage.py`).
//!
//! Usage-window plans show how much of each server allowance is used and, per priced row, the
//! gateway's `usage_multiplier` against one base model. This module holds the pure shaping
//! helpers shared by the Portal snapshot normalizer and the dashboard `model.options` rows:
//! gauge style/bar/percent formatting, `plan_usage` payload derivation, free/subscription rows,
//! and the multiplier chip. It never fetches or derives prices from catalog numbers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::nous_account::{
    DefaultPortalAccountSeams, NousPortalAccountInfo, PortalAccountOptions, PortalAccountSeams,
    cached_nous_portal_account_info_at, get_nous_portal_account_info_with,
};
use crate::pricing::{PricingEntry, price_float};
use crate::usage_gauges::{WindowGauge, all_scope, parse_gauges_at};

pub const BAR_WIDTH: usize = 10;
/// The multiplier sign the chips use (a real multiplication sign, not the letter x).
pub const MULTIPLIER_SIGN: &str = "\u{00d7}";
/// A multiplier above this is not a real price ratio: the row shows no chip.
pub const MAX_USAGE_MULTIPLIER: f64 = 100_000.0;
pub const GAUGE_TOP_TIER: &str = "top_tier";
const YELLOW_BELOW: f64 = 0.5;
const RED_BELOW: f64 = 0.2;
const BP_FULL: i64 = 10_000;
const MAX_HOOK_FEATURED: usize = 128;

/// One server allowance and when it refills, in the server's order.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageGauge {
    pub label: String,
    pub left_fraction: f64,
    pub resets_at_ms: Option<i64>,
    pub scope: String,
    pub title: String,
}

impl UsageGauge {
    pub fn from_window_gauge(gauge: &WindowGauge) -> Self {
        Self {
            label: gauge.id.clone(),
            left_fraction: 1.0 - gauge.used_fraction(),
            resets_at_ms: gauge.resets_at_ms,
            scope: gauge.scope.clone(),
            title: gauge.label.clone(),
        }
    }

    pub fn from_payload(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())?
            .to_owned();
        let left_fraction = match object.get("left_fraction")? {
            Value::Number(number) => number.as_f64()?,
            Value::String(text) => text.trim().parse::<f64>().ok()?,
            _ => return None,
        };
        if !left_fraction.is_finite() {
            return None;
        }
        let scope = match object.get("scope").and_then(Value::as_str).unwrap_or("all") {
            "top_tier" => "top_tier",
            _ => "all",
        }
        .to_owned();
        let title = object
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(&label)
            .to_owned();
        Some(Self {
            label,
            left_fraction: clamp_fraction(left_fraction),
            resets_at_ms: object.get("resets_at_ms").and_then(Value::as_i64),
            scope,
            title,
        })
    }

    pub fn used_fraction(&self) -> f64 {
        1.0 - clamp_fraction(self.left_fraction)
    }

    pub fn style(&self) -> &'static str {
        gauge_style(self.left_fraction)
    }

    pub fn bar(&self) -> String {
        render_bar(self.used_fraction())
    }

    pub fn percent_used(&self) -> String {
        format_percent_used(self.used_fraction())
    }
}

/// What the pickers need to draw a usage-window plan, derived from the Portal account snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PickerUsage {
    pub plan: Option<String>,
    pub gauges: Vec<UsageGauge>,
    pub paused_reason: Option<String>,
    pub featured_model_ids: Vec<String>,
    pub free_ids: BTreeSet<String>,
    pub subscription_ids: BTreeSet<String>,
    pub credits_pay: Option<bool>,
}

impl PickerUsage {
    /// `picker_usage_from_account`: only a usage-window plan with at least one all-scope gauge
    /// carries plan chrome. Never panics on malformed payloads.
    pub fn from_portal_payload(payload: &Value, now_ms: i64) -> Option<Self> {
        let object = payload.as_object()?;
        if object.get("logged_in").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let plan = object
            .get("subscription")
            .and_then(|subscription| subscription.get("plan"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned);
        let window = object.get("usage_window")?.as_object()?;
        let parsed = parse_gauges_at(window.get("gauges")?, now_ms)?;
        if all_scope(&parsed).is_empty() {
            return None;
        }
        let gauges: Vec<UsageGauge> = parsed.iter().map(UsageGauge::from_window_gauge).collect();
        let mut featured_model_ids = Vec::new();
        if let Some(values) = window.get("featured_model_ids").and_then(Value::as_array) {
            for value in values.iter().take(MAX_HOOK_FEATURED) {
                let Some(model) = value.as_str().map(str::trim).filter(|m| !m.is_empty()) else {
                    continue;
                };
                if !featured_model_ids.iter().any(|known| known == model) {
                    featured_model_ids.push(model.to_owned());
                }
            }
        }
        let paused_reason = window
            .get("paused_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        let credits_pay = credits_pay(object, window);
        Some(Self {
            plan,
            gauges,
            paused_reason,
            featured_model_ids,
            free_ids: BTreeSet::new(),
            subscription_ids: BTreeSet::new(),
            credits_pay,
        })
    }

    /// Round-trip a `plan_usage` payload stored on a cached snapshot.
    pub fn from_payload(payload: &Value) -> Option<Self> {
        let object = payload.as_object()?;
        if object.get("kind").and_then(Value::as_str) != Some("usage_window") {
            return None;
        }
        let gauges = object
            .get("gauges")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(UsageGauge::from_payload)
            .collect::<Vec<_>>();
        if gauges.is_empty() {
            return None;
        }
        let string = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let list = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        Some(Self {
            plan: string("plan"),
            gauges,
            paused_reason: string("paused_reason"),
            featured_model_ids: list("featured_model_ids"),
            free_ids: BTreeSet::new(),
            subscription_ids: list("subscription_model_ids").into_iter().collect(),
            credits_pay: object.get("credits_pay").and_then(Value::as_bool),
        })
    }

    /// `picker_usage_from_account`: a normalized Portal account snapshot → plan chrome, or None
    /// when there is nothing to gauge (only a complete usage-window plan has chrome). Never panics.
    pub fn from_portal_account(info: Option<&NousPortalAccountInfo>) -> Option<Self> {
        let info = info?;
        if !info.logged_in {
            return None;
        }
        let window = info.usage_window.as_ref()?;
        if !window.is_complete_window() {
            return None;
        }
        let gauges: Vec<UsageGauge> = window
            .gauges
            .as_deref()?
            .iter()
            .map(UsageGauge::from_window_gauge)
            .collect();
        let plan = info
            .subscription
            .as_ref()
            .and_then(|subscription| subscription.plan.clone());
        let mut featured_model_ids = Vec::new();
        for model in window
            .featured_model_ids
            .as_deref()
            .unwrap_or_default()
            .iter()
            .take(MAX_HOOK_FEATURED)
        {
            if !featured_model_ids.iter().any(|known| known == model) {
                featured_model_ids.push(model.clone());
            }
        }
        let paused_reason = window
            .paused_reason
            .clone()
            .filter(|reason| !reason.is_empty());
        let credits_pay = if window.keep_going_on_credits == Some(false) {
            Some(false)
        } else {
            info.paid_service_access_info
                .as_ref()
                .and_then(|access| access.purchased_credits_remaining)
                .map(|purchased| purchased > 0.0)
        };
        Some(Self {
            plan,
            gauges,
            paused_reason,
            featured_model_ids,
            free_ids: BTreeSet::new(),
            subscription_ids: BTreeSet::new(),
            credits_pay,
        })
    }

    /// Attach which rows of `pricing` draw nothing from the window or are subscription-billed.
    pub fn with_pricing(mut self, pricing: &BTreeMap<String, PricingEntry>) -> Self {
        let mut free = BTreeSet::new();
        let mut subscribed = BTreeSet::new();
        for (model_id, entry) in pricing {
            if is_model_free(model_id, Some(entry)) {
                free.insert(model_id.clone());
            }
            if is_subscription_billed(entry) {
                subscribed.insert(model_id.clone());
            }
        }
        self.free_ids = free;
        self.subscription_ids = subscribed;
        self
    }

    pub fn gauge(&self, label: &str) -> Option<&UsageGauge> {
        self.gauges.iter().find(|gauge| gauge.label == label)
    }

    /// The spent all-scope allowance that stops this model (of several, the one that frees up
    /// last), or None while it still has included room. A free model is never stopped.
    pub fn exhausted_gauge(&self, model_id: &str) -> Option<&UsageGauge> {
        if self.free_ids.contains(model_id) || model_id.ends_with(":free") {
            return None;
        }
        let mut spent: Vec<&UsageGauge> = self
            .gauges
            .iter()
            .filter(|gauge| gauge.scope == "all" && gauge.left_fraction <= 0.0)
            .collect();
        spent.sort_by_key(|gauge| gauge.resets_at_ms.unwrap_or(0));
        spent.pop()
    }

    /// A full allowance stops the model and top-up credits will not pay for it.
    pub fn blocks(&self, model_id: &str) -> bool {
        self.credits_pay != Some(true) && self.exhausted_gauge(model_id).is_some()
    }

    /// Wire shape for `model.options` (`ModelOptionProvider.plan_usage`).
    pub fn to_payload(&self) -> Value {
        let gauges: Vec<Value> = self
            .gauges
            .iter()
            .map(|gauge| {
                json!({
                    "label": gauge.label,
                    "left_fraction": round_fraction(gauge.left_fraction),
                    "style": gauge.style(),
                    "resets_at_ms": gauge.resets_at_ms,
                    "scope": gauge.scope,
                    "title": gauge.title,
                })
            })
            .collect();
        json!({
            "kind": "usage_window",
            "plan": self.plan,
            "gauges": gauges,
            "subscription_model_ids": self.subscription_ids.iter().cloned().collect::<Vec<_>>(),
            "featured_model_ids": self.featured_model_ids,
            "paused_reason": self.paused_reason,
            "credits_pay": self.credits_pay,
        })
    }
}

/// Picker row metadata derived from a stored `plan_usage` payload and raw pricing.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanChrome {
    pub plan_usage: Value,
    pub usage_free_models: Vec<String>,
    pub usage_multipliers: BTreeMap<String, f64>,
    pub subscription_model_ids: Vec<String>,
}

/// `inventory._attach_nous_plan_usage` / `with_pricing` row decoration: refresh the plan payload
/// with subscription ids, compute free rows (in model order) and collect gateway multipliers.
pub fn decorate_plan_usage(
    plan_usage: &Value,
    models: &[String],
    raw_pricing: &BTreeMap<String, PricingEntry>,
) -> Option<PlanChrome> {
    let usage = PickerUsage::from_payload(plan_usage)?;
    let filtered: BTreeMap<String, PricingEntry> = models
        .iter()
        .filter_map(|model| {
            raw_pricing
                .get(model)
                .map(|entry| (model.clone(), entry.clone()))
        })
        .collect();
    let usage = usage.with_pricing(&filtered);
    let usage_free_models = models
        .iter()
        .filter(|model| is_model_free(model, filtered.get(*model)))
        .cloned()
        .collect();
    let usage_multipliers = models
        .iter()
        .filter_map(|model| {
            filtered
                .get(model)
                .and_then(|entry| entry.usage_multiplier)
                .filter(|value| value.is_finite() && *value > 0.0 && *value <= MAX_USAGE_MULTIPLIER)
                .map(|value| (model.clone(), value))
        })
        .collect();
    let subscription_model_ids = usage.subscription_ids.iter().cloned().collect();
    Some(PlanChrome {
        plan_usage: usage.to_payload(),
        usage_free_models,
        usage_multipliers,
        subscription_model_ids,
    })
}

fn credits_pay(object: &Map<String, Value>, window: &Map<String, Value>) -> Option<bool> {
    if window.get("keep_going_on_credits").and_then(Value::as_bool) == Some(false) {
        return Some(false);
    }
    let purchased = object
        .get("paid_service_access_info")
        .and_then(|info| info.get("purchased_credits_remaining"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        })?;
    purchased.is_finite().then_some(purchased > 0.0)
}

pub fn clamp_fraction(value: f64) -> f64 {
    if !value.is_finite() || value < 0.0 {
        0.0
    } else {
        value.min(1.0)
    }
}

fn round_fraction(value: f64) -> f64 {
    (clamp_fraction(value) * 10_000.0).round() / 10_000.0
}

/// Allowance color: green under half used, yellow from 50%, red once 80%+ is used.
pub fn gauge_style(left_fraction: f64) -> &'static str {
    let left = clamp_fraction(left_fraction);
    if left < RED_BELOW {
        "red"
    } else if left < YELLOW_BELOW {
        "yellow"
    } else {
        "green"
    }
}

fn filled_cells(fraction: f64, width: usize) -> usize {
    let value = clamp_fraction(fraction);
    let mut filled = (value * width as f64).round() as usize;
    if value > 0.0 && filled == 0 {
        filled = 1;
    }
    if value < 1.0 && filled == width {
        filled = width.saturating_sub(1);
    }
    filled
}

/// `[||||      ]` — filled cells are *fraction* (used fraction for gauges). Any non-zero value
/// shows at least one cell and a non-full one always leaves one empty.
pub fn render_bar(fraction: f64) -> String {
    render_bar_width(fraction, BAR_WIDTH)
}

pub fn render_bar_width(fraction: f64, width: usize) -> String {
    let filled = filled_cells(fraction, width);
    format!(
        "[{}{}]",
        "|".repeat(filled),
        " ".repeat(width.saturating_sub(filled))
    )
}

/// Whole-percent used: any sliver reads `<1%` (never `0%`), `100%` only when exhausted.
pub fn format_percent_used(used_fraction: f64) -> String {
    let fraction = clamp_fraction(used_fraction);
    // Mirror upstream `int(round(clamp * 10000, 6))`: round to six decimals, then truncate.
    let rounded = (fraction * BP_FULL as f64 * 1_000_000.0).round() / 1_000_000.0;
    let bp = rounded as i64;
    if bp <= 0 {
        "0%".to_owned()
    } else if bp < 100 {
        "<1%".to_owned()
    } else {
        format!("{}%", bp / 100)
    }
}

/// Whether a pricing row is billed to a subscription the account holds.
pub fn is_subscription_billed(entry: &PricingEntry) -> bool {
    entry.billing_mode.as_deref() == Some("subscription")
}

fn zero_priced(entry: &PricingEntry) -> bool {
    let parse = |text: &str| price_float(&Value::String(text.to_owned()), false);
    match (parse(&entry.prompt), parse(&entry.completion)) {
        (Some(prompt), Some(completion)) => prompt <= 0.0 && completion <= 0.0,
        _ => false,
    }
}

/// `_is_model_free`: `:free` ids, zero prompt+completion rows, subscription-billed rows or an
/// explicit `isFree` flag. Missing pricing is not a promise of free.
pub fn is_model_free(model_id: &str, entry: Option<&PricingEntry>) -> bool {
    if model_id.ends_with(":free") {
        return true;
    }
    let Some(entry) = entry else {
        return false;
    };
    is_subscription_billed(entry) || zero_priced(entry) || entry.is_free == Some(true)
}

/// The gateway's `usage_multiplier` on a pricing row: finite, above 0 and at most
/// [`MAX_USAGE_MULTIPLIER`]. Already validated when parsed; re-checked for callers building rows.
pub fn usage_multiplier(entry: &PricingEntry) -> Option<f64> {
    entry
        .usage_multiplier
        .filter(|value| value.is_finite() && *value > 0.0 && *value <= MAX_USAGE_MULTIPLIER)
}

/// `<0.1×` below 0.1, else the gateway's rounded value as sent (`0.4×`, `3×`, `15×`).
pub fn format_usage_multiplier(value: f64) -> String {
    if value < 0.1 {
        return format!("<0.1{MULTIPLIER_SIGN}");
    }
    let number = if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{:.1}", (value * 10.0 + 0.5).floor() / 10.0)
    };
    format!("{number}{MULTIPLIER_SIGN}")
}

/// The chip a window-plan picker row shows: `Free` (wins over any multiplier), the multiplier, or
/// empty. A subscription-billed row gets none.
pub fn usage_chip_label(model_id: &str, pricing: &BTreeMap<String, PricingEntry>) -> String {
    let Some(entry) = pricing.get(model_id) else {
        return String::new();
    };
    if is_subscription_billed(entry) {
        return String::new();
    }
    if is_model_free(model_id, Some(entry)) {
        return "Free".to_owned();
    }
    usage_multiplier(entry)
        .map(format_usage_multiplier)
        .unwrap_or_default()
}

/// `(recommended, other)` — the plan's featured picks that are listed (plan order), then every
/// other listed model in catalog order.
pub fn split_recommended(model_ids: &[String], featured: &[String]) -> (Vec<String>, Vec<String>) {
    let listed: BTreeSet<&str> = model_ids.iter().map(String::as_str).collect();
    let mut head = Vec::new();
    for model in featured {
        if listed.contains(model.as_str()) && !head.iter().any(|known| known == model) {
            head.push(model.clone());
        }
    }
    let seen: BTreeSet<&str> = head.iter().map(String::as_str).collect();
    let rest = model_ids
        .iter()
        .filter(|model| !seen.contains(model.as_str()))
        .cloned()
        .collect();
    (head, rest)
}

/// The plan's featured picks first (plan order, only those listed), then the rest unchanged.
pub fn featured_first(model_ids: &[String], featured: &[String]) -> Vec<String> {
    let (mut head, rest) = split_recommended(model_ids, featured);
    head.extend(rest);
    head
}

/// `nous_picker_usage`: PickerUsage from the cached Portal account snapshot. Cache-only by default
/// so a picker never adds a round trip; `warm` fetches once (filling the 60s cache) when no fresh
/// snapshot is present, forcing a fetch only for a known window plan (a JWT snapshot carries no
/// gauges). `any_age` reads the last snapshot past the 60s TTL for plan-shape callers. Never fails.
pub fn nous_picker_usage(
    profile_root: &Path,
    warm: bool,
    any_age: bool,
    now_ms: i64,
) -> Option<PickerUsage> {
    let options = PortalAccountOptions::default();
    nous_picker_usage_with(
        profile_root,
        warm,
        any_age,
        now_ms,
        &DefaultPortalAccountSeams,
        &options,
    )
}

/// [`nous_picker_usage`] with injected account seams and clock options.
pub fn nous_picker_usage_with(
    profile_root: &Path,
    warm: bool,
    any_age: bool,
    _now_ms: i64,
    seams: &dyn PortalAccountSeams,
    options: &PortalAccountOptions,
) -> Option<PickerUsage> {
    if warm
        && cached_nous_portal_account_info_at(profile_root, seams, false, options.monotonic_now)
            .is_none()
    {
        let stale =
            cached_nous_portal_account_info_at(profile_root, seams, true, options.monotonic_now);
        let on_window = stale
            .as_ref()
            .and_then(|info| info.usage_window.as_ref())
            .is_some_and(|window| window.is_complete_window());
        let mut fetch_options = options.clone();
        fetch_options.force_fresh = on_window;
        let _ = get_nous_portal_account_info_with(profile_root, seams, &fetch_options);
    }
    let snapshot =
        cached_nous_portal_account_info_at(profile_root, seams, any_age, options.monotonic_now);
    PickerUsage::from_portal_account(snapshot.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::PricingEntry;

    const NOW_MS: i64 = 1_800_000_000_000;

    fn portal_payload() -> Value {
        json!({
            "logged_in": true,
            "subscription": {"plan": "Pro"},
            "paid_service_access_info": {"purchased_credits_remaining": 5.0},
            "usage_window": {
                "gauges": [
                    {"id": "day", "scope": "all", "label": "Today", "used_bp": 10000, "resets_at_ms": NOW_MS + 3_600_000},
                    {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": NOW_MS + 86_400_000},
                    {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000}
                ],
                "featured_model_ids": ["vendor/top", "vendor/top", ""],
                "paused_reason": "",
                "keep_going_on_credits": true
            }
        })
    }

    #[test]
    fn gauge_style_bar_percent_and_multiplier_edges() {
        assert_eq!(gauge_style(0.8), "green");
        assert_eq!(gauge_style(0.49), "yellow");
        assert_eq!(gauge_style(0.19), "red");
        assert_eq!(gauge_style(f64::NAN), "red");
        assert_eq!(render_bar(0.0), "[          ]");
        assert_eq!(render_bar(1.0), "[||||||||||]");
        assert_eq!(render_bar(10.0), "[||||||||||]");
        assert_eq!(render_bar(0.001), "[|         ]");
        assert_eq!(render_bar(0.999), "[||||||||| ]");
        assert_eq!(format_percent_used(0.004), "<1%");
        assert_eq!(format_percent_used(0.0), "0%");
        assert_eq!(format_percent_used(0.999), "99%");
        assert_eq!(format_percent_used(1.0), "100%");
        assert_eq!(format_usage_multiplier(0.05), "<0.1\u{00d7}");
        assert_eq!(format_usage_multiplier(0.25), "0.3\u{00d7}");
        assert_eq!(format_usage_multiplier(3.0), "3\u{00d7}");
        assert_eq!(format_usage_multiplier(15.0), "15\u{00d7}");
    }

    #[test]
    fn plan_usage_payload_derives_gauges_credits_and_chrome() {
        let usage = PickerUsage::from_portal_payload(&portal_payload(), NOW_MS).unwrap();
        assert_eq!(usage.plan.as_deref(), Some("Pro"));
        assert_eq!(usage.gauges.len(), 3);
        assert_eq!(usage.gauges[0].label, "day");
        assert_eq!(usage.gauges[0].used_fraction(), 1.0);
        assert_eq!(usage.gauges[0].style(), "red");
        assert_eq!(usage.gauges[0].bar(), "[||||||||||]");
        assert_eq!(usage.featured_model_ids, ["vendor/top"]);
        assert_eq!(usage.paused_reason, None);
        assert_eq!(usage.credits_pay, Some(true));
        assert!(!usage.blocks("vendor/paid"));

        let mut pricing = BTreeMap::new();
        pricing.insert(
            "vendor/paid".to_owned(),
            PricingEntry {
                prompt: "0.000003".to_owned(),
                completion: "0.000015".to_owned(),
                usage_multiplier: Some(3.0),
                ..PricingEntry::default()
            },
        );
        pricing.insert(
            "vendor/free".to_owned(),
            PricingEntry {
                prompt: "0".to_owned(),
                completion: "0".to_owned(),
                ..PricingEntry::default()
            },
        );
        pricing.insert(
            "vendor/sub".to_owned(),
            PricingEntry {
                prompt: "0.000001".to_owned(),
                completion: "0.000002".to_owned(),
                billing_mode: Some("subscription".to_owned()),
                ..PricingEntry::default()
            },
        );
        let usage = usage.with_pricing(&pricing);
        assert!(usage.free_ids.contains("vendor/free"));
        assert!(usage.free_ids.contains("vendor/sub"));
        assert_eq!(usage.subscription_ids.len(), 1);
        // Credits are on, so a full allowance does not block in the picker.
        assert!(!usage.blocks("vendor/paid"));
        assert!(!usage.blocks("vendor/free"));
        assert_eq!(usage.exhausted_gauge("vendor/paid").unwrap().label, "day");
        assert_eq!(usage_chip_label("vendor/paid", &pricing), "3\u{00d7}");
        assert_eq!(usage_chip_label("vendor/free", &pricing), "Free");
        assert_eq!(usage_chip_label("vendor/sub", &pricing), "");

        let payload = usage.to_payload();
        assert_eq!(payload["kind"], "usage_window");
        assert_eq!(payload["plan"], "Pro");
        assert_eq!(payload["gauges"][0]["left_fraction"], 0.0);
        assert_eq!(payload["gauges"][0]["style"], "red");
        assert_eq!(payload["gauges"][1]["left_fraction"], 0.6);
        assert_eq!(payload["gauges"][1]["style"], "green");
        assert_eq!(payload["subscription_model_ids"], json!(["vendor/sub"]));
        assert_eq!(payload["credits_pay"], true);

        let round_trip = PickerUsage::from_payload(&payload).unwrap();
        assert_eq!(round_trip.plan, usage.plan);
        assert_eq!(round_trip.gauges.len(), 3);
        assert_eq!(round_trip.subscription_ids.len(), 1);

        // Credits off means a full allowance blocks paid rows.
        let mut stopped = portal_payload();
        stopped["usage_window"]["keep_going_on_credits"] = json!(false);
        let stopped = PickerUsage::from_portal_payload(&stopped, NOW_MS)
            .unwrap()
            .with_pricing(&pricing);
        assert_eq!(stopped.credits_pay, Some(false));
        assert!(stopped.blocks("vendor/paid"));
        assert!(!stopped.blocks("vendor/free"));
    }

    #[test]
    fn portal_payload_without_all_scope_gauges_has_no_plan_usage() {
        let top_only = json!({
            "logged_in": true,
            "usage_window": {
                "gauges": [
                    {"id": "top_tier", "scope": "top_tier", "label": "Large models", "used_bp": 100}
                ]
            }
        });
        assert!(PickerUsage::from_portal_payload(&top_only, NOW_MS).is_none());
        assert!(PickerUsage::from_portal_payload(&json!({"logged_in": false}), NOW_MS).is_none());
        assert!(PickerUsage::from_portal_payload(&json!({}), NOW_MS).is_none());
    }

    #[test]
    fn decorate_plan_usage_orders_free_models_and_collects_multipliers() {
        let payload = PickerUsage::from_portal_payload(&portal_payload(), NOW_MS)
            .unwrap()
            .to_payload();
        let models = vec![
            "vendor/paid".to_owned(),
            "vendor/free:free".to_owned(),
            "vendor/flat".to_owned(),
        ];
        let mut pricing = BTreeMap::new();
        pricing.insert(
            "vendor/paid".to_owned(),
            PricingEntry {
                prompt: "0.000003".to_owned(),
                completion: "0.000015".to_owned(),
                usage_multiplier: Some(0.4),
                ..PricingEntry::default()
            },
        );
        pricing.insert(
            "vendor/flat".to_owned(),
            PricingEntry {
                prompt: "0".to_owned(),
                completion: "0".to_owned(),
                usage_multiplier: Some(2.0),
                ..PricingEntry::default()
            },
        );
        let chrome = decorate_plan_usage(&payload, &models, &pricing).unwrap();
        assert_eq!(
            chrome.usage_free_models,
            ["vendor/free:free", "vendor/flat"]
        );
        assert_eq!(chrome.usage_multipliers.get("vendor/paid"), Some(&0.4));
        assert_eq!(chrome.usage_multipliers.get("vendor/flat"), Some(&2.0));
        assert!(!chrome.usage_multipliers.contains_key("vendor/free:free"));
        assert_eq!(chrome.plan_usage["kind"], "usage_window");
    }

    #[test]
    fn featured_order_keeps_only_listed_models_once() {
        let ids = vec![
            "b".to_owned(),
            "a".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];
        let featured = vec![
            "c".to_owned(),
            "missing".to_owned(),
            "a".to_owned(),
            "c".to_owned(),
        ];
        assert_eq!(
            featured_first(&ids, &featured),
            [
                "c".to_owned(),
                "a".to_owned(),
                "b".to_owned(),
                "d".to_owned()
            ]
        );
        assert_eq!(split_recommended(&ids, &[]), (vec![], ids));
    }
}
