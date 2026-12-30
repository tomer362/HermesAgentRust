//! Usage-window allowance gauges (`agent/usage_gauges.py`).
//!
//! The Portal account (`usage_window.gauges`) and the API
//! (`x-nous-credits-window-gauges`, also on the 402) send the same server-owned list, in
//! display order. Hermes keeps only its own words for the ids it knows; any other id shows the
//! server's label.

use serde_json::Value;

/// Basis points for a full allowance.
pub const BP_FULL: i64 = 10_000;
pub const SCOPE_ALL: &str = "all";
pub const SCOPE_TOP_TIER: &str = "top_tier";
/// The pause reasons that mean the subscription payment failed. Any other reason is still a
/// pause, with copy that does not claim a payment failed.
pub const PAYMENT_PAUSE_REASONS: &[&str] = &["payment_past_due"];

/// A reset more than a year ahead is a bad stamp (the longest allowance is a month): shown as
/// unknown, never as a date or a duration decades away.
const RESET_MAX_AHEAD_MS: i64 = 366 * 86_400_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowGauge {
    pub id: String,
    /// [`SCOPE_ALL`] or [`SCOPE_TOP_TIER`].
    pub scope: String,
    /// The server's display fallback.
    pub label: String,
    /// 0..=10000.
    pub used_bp: i64,
    pub resets_at_ms: Option<i64>,
}

impl WindowGauge {
    pub fn full(&self) -> bool {
        self.used_bp >= BP_FULL
    }

    pub fn used_fraction(&self) -> f64 {
        (self.used_bp as f64 / BP_FULL as f64).clamp(0.0, 1.0)
    }
}

pub fn paused_for_payment(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| PAYMENT_PAUSE_REASONS.contains(&reason))
}

/// `parse_gauges`: the wire list (a JSON array, or its string form from a header) → gauges in
/// order. `None` when absent, unreadable or empty. An entry with an unknown scope, a repeated
/// id or a bad percent is dropped: an older Hermes must never misread a kind of limit it does
/// not know.
pub fn parse_gauges(value: &Value) -> Option<Vec<WindowGauge>> {
    parse_gauges_at(value, chrono::Utc::now().timestamp_millis())
}

/// [`parse_gauges`] with an injected clock (milliseconds since epoch) for deterministic tests.
pub fn parse_gauges_at(value: &Value, now_ms: i64) -> Option<Vec<WindowGauge>> {
    let parsed: Value = match value {
        Value::String(text) => serde_json::from_str(text).ok()?,
        other => other.clone(),
    };
    let items = parsed.as_array()?;
    let mut out: Vec<WindowGauge> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let scope = object.get("scope").and_then(Value::as_str).unwrap_or("");
        if !matches!(scope, SCOPE_ALL | SCOPE_TOP_TIER) || seen.iter().any(|known| known == id) {
            continue;
        }
        let used_bp = match object.get("used_bp") {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        };
        let Some(used_bp) = used_bp.filter(|bp| (0..=BP_FULL).contains(bp)) else {
            continue;
        };
        let reset = plausible_reset_ms(object.get("resets_at_ms"), now_ms);
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id)
            .to_owned();
        seen.push(id.to_owned());
        out.push(WindowGauge {
            id: id.to_owned(),
            scope: scope.to_owned(),
            label,
            used_bp,
            resets_at_ms: reset,
        });
    }
    (!out.is_empty()).then_some(out)
}

fn plausible_reset_ms(value: Option<&Value>, now_ms: i64) -> Option<i64> {
    let stamp = match value? {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }?;
    (stamp > 0 && stamp <= now_ms.saturating_add(RESET_MAX_AHEAD_MS)).then_some(stamp)
}

pub fn all_scope(gauges: &[WindowGauge]) -> Vec<&WindowGauge> {
    gauges
        .iter()
        .filter(|gauge| gauge.scope == SCOPE_ALL)
        .collect()
}

pub fn top_tier_gauge(gauges: &[WindowGauge]) -> Option<&WindowGauge> {
    gauges.iter().find(|gauge| gauge.scope == SCOPE_TOP_TIER)
}

/// The all-scope gauge that binds: of the full ones, the one that frees up LAST (with the day
/// and the week both full, the day's reset alone lets nothing through); else the fullest (ties
/// → first listed).
pub fn binding_gauge(gauges: &[WindowGauge]) -> Option<&WindowGauge> {
    let alls: Vec<&WindowGauge> = gauges
        .iter()
        .filter(|gauge| gauge.scope == SCOPE_ALL)
        .collect();
    if alls.is_empty() {
        return None;
    }
    let full: Vec<&WindowGauge> = alls.iter().copied().filter(|g| g.full()).collect();
    if !full.is_empty() {
        let mut best = full[0];
        for gauge in full.into_iter().skip(1) {
            if gauge.resets_at_ms.unwrap_or(0) > best.resets_at_ms.unwrap_or(0) {
                best = gauge;
            }
        }
        return Some(best);
    }
    let mut best = alls[0];
    for gauge in alls.into_iter().skip(1) {
        if gauge.used_bp > best.used_bp {
            best = gauge;
        }
    }
    Some(best)
}

/// Hermes's words for the ids it knows: (row title, "for <phrase>", "your <name> limit",
/// picker short name).
fn words(gauge: &WindowGauge) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    match gauge.id.as_str() {
        "day" => Some(("Today", "today", "daily", "today")),
        "week" => Some(("This week", "this week", "weekly", "week")),
        "month" => Some(("This month", "this month", "monthly", "month")),
        "top_tier" => Some((
            "Large models (monthly)",
            "your monthly large-model usage",
            "monthly large-model",
            "large models (monthly)",
        )),
        _ => None,
    }
}

/// Row title in `/usage`: `Today`; an unknown id shows the server's label.
pub fn gauge_title(gauge: &WindowGauge) -> String {
    words(gauge)
        .map(|words| words.0.to_owned())
        .unwrap_or_else(|| gauge.label.clone())
}

/// `You've hit your <name> limit`: `daily`; an unknown id shows the server's label.
pub fn gauge_limit_name(gauge: &WindowGauge) -> String {
    words(gauge)
        .map(|words| words.2.to_owned())
        .unwrap_or_else(|| gauge.label.clone())
}

/// Picker summary row name: `today`; an unknown id shows the server's label.
pub fn gauge_short(gauge: &WindowGauge) -> String {
    words(gauge)
        .map(|words| words.3.to_owned())
        .unwrap_or_else(|| gauge.label.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW_MS: i64 = 1_800_000_000_000;

    fn gauges() -> Value {
        json!([
            {"id": "day", "scope": "all", "label": "Today", "used_bp": 7600, "resets_at_ms": NOW_MS + 3_600_000},
            {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": NOW_MS + 86_400_000},
            {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000}
        ])
    }

    #[test]
    fn parses_valid_gauges_and_drops_unknown_or_malformed_entries() {
        let parsed = parse_gauges_at(&gauges(), NOW_MS).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id, "day");
        assert_eq!(parsed[0].used_fraction(), 0.76);
        assert!(parsed[2].full());
        assert_eq!(binding_gauge(&parsed).unwrap().id, "day");
        assert_eq!(top_tier_gauge(&parsed).unwrap().id, "top_tier");

        let cleaned = parse_gauges_at(
            &json!([
                {"id": "day", "scope": "all", "used_bp": 100},
                {"id": "day", "scope": "all", "used_bp": 200},
                {"id": "x", "scope": "per_model", "used_bp": 1},
                {"id": "y", "scope": "all", "used_bp": 10001},
                {"id": "z", "scope": "all", "used_bp": true},
                {"id": "w", "scope": "all", "used_bp": 1, "resets_at_ms": NOW_MS + 400 * 86_400_000}
            ]),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(cleaned.len(), 2);
        assert_eq!(cleaned[0].id, "day");
        assert_eq!(cleaned[1].id, "w");
        assert_eq!(cleaned[1].resets_at_ms, None);
        assert_eq!(gauge_title(&cleaned[1]), "w");
    }

    #[test]
    fn accepts_header_strings_and_binds_full_gauge_with_latest_reset() {
        let parsed = parse_gauges_at(&Value::String(gauges().to_string()), NOW_MS).unwrap();
        assert_eq!(parsed[0].scope, SCOPE_ALL);
        let full = vec![
            WindowGauge {
                id: "day".into(),
                scope: "all".into(),
                label: "Today".into(),
                used_bp: 10_000,
                resets_at_ms: Some(10),
            },
            WindowGauge {
                id: "week".into(),
                scope: "all".into(),
                label: "This week".into(),
                used_bp: 10_000,
                resets_at_ms: Some(20),
            },
        ];
        assert_eq!(binding_gauge(&full).unwrap().id, "week");
        assert_eq!(gauge_limit_name(&full[0]), "daily");
        assert_eq!(gauge_short(&full[1]), "week");
        assert!(paused_for_payment(Some("payment_past_due")));
        assert!(!paused_for_payment(Some("other")));
        assert!(parse_gauges_at(&json!([]), NOW_MS).is_none());
        assert!(parse_gauges_at(&json!("not json"), NOW_MS).is_none());
    }
}
