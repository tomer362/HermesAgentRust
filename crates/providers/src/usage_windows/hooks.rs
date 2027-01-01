//! Plugin `fetch_account_usage` hook dispatch (`agent/account_usage.py`).
//!
//! A plugin provider can expose account usage through the plugin host's `fetch_account_usage`
//! lifecycle hook. The host already isolates callback failures and bounds each callback with the
//! configured hook timeout; this module owns the provider-side contract: parse a JSON snapshot
//! returned by a hook (never trusting unknown shapes or unbounded lists), aggregate the bounded
//! results in plugin order, and expose an injectable runner seam for CLI/dashboard fetchers.

use async_trait::async_trait;
use serde_json::Value;

use crate::usage_windows::{UsageSnapshot, UsageWindow, epoch_to_iso, parse_timestamp};

/// Maximum hook results inspected per fetch.
pub const MAX_HOOK_RESULTS: usize = 8;
/// Maximum windows accepted from one hook snapshot.
pub const MAX_HOOK_WINDOWS: usize = 32;
/// Maximum detail lines accepted from one hook snapshot.
pub const MAX_HOOK_DETAILS: usize = 32;
const MAX_LABEL_CHARS: usize = 128;
const MAX_DETAIL_CHARS: usize = 512;

/// Injectable seam used by CLI/usage surfaces to invoke plugin usage hooks without depending on
/// the plugin host directly (tests inject deterministic fakes).
#[async_trait]
pub trait AccountUsageHookRunner: Send + Sync {
    async fn fetch_account_usage(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<Vec<Value>, String>;
}

fn bounded_string(value: Option<&Value>, limit: usize) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(limit).collect())
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    number.is_finite().then_some(number)
}

/// Parse one plugin hook return value into a [`UsageSnapshot`]. Accepts either the snapshot
/// object itself or `{"snapshot": {...}}`; returns `None` for empty, malformed or secret-only
/// shapes so a broken hook never fabricates a gauge.
pub fn parse_hook_snapshot(payload: &Value, provider: &str, now: f64) -> Option<UsageSnapshot> {
    let parsed: Value = match payload {
        Value::String(text) => {
            if text.len() > 256 * 1024 {
                return None;
            }
            serde_json::from_str(text).ok()?
        }
        other => other.clone(),
    };
    let object = parsed
        .get("snapshot")
        .and_then(Value::as_object)
        .or_else(|| parsed.as_object())?;
    let requested = provider.trim();
    let payload_provider = object
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let provider_name = match payload_provider {
        Some(name)
            if requested.is_empty()
                || crate::catalog::normalize_provider(name)
                    == crate::catalog::normalize_provider(requested) =>
        {
            name.to_owned()
        }
        Some(_) => requested.to_owned(),
        None => requested.to_owned(),
    };
    let windows: Vec<UsageWindow> = object
        .get("windows")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(MAX_HOOK_WINDOWS)
                .filter_map(|item| {
                    let window = item.as_object()?;
                    let label = bounded_string(window.get("label"), MAX_LABEL_CHARS)?;
                    let used_percent =
                        finite_number(window.get("used_percent")).filter(|value| value.is_finite());
                    let resets_at = window
                        .get("resets_at")
                        .and_then(parse_timestamp)
                        .map(epoch_to_iso);
                    let scope = match window.get("scope").and_then(Value::as_str) {
                        Some("model") => "model",
                        _ => "account",
                    };
                    Some(UsageWindow {
                        label,
                        used_percent,
                        resets_at,
                        scope: scope.to_owned(),
                        detail: bounded_string(window.get("detail"), MAX_DETAIL_CHARS),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let details: Vec<String> = object
        .get("details")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(MAX_HOOK_DETAILS)
                .filter_map(|item| {
                    bounded_string(Some(item), MAX_DETAIL_CHARS).filter(|line| !line.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    let unavailable_reason = bounded_string(object.get("unavailable_reason"), MAX_DETAIL_CHARS);
    if windows.is_empty() && details.is_empty() && unavailable_reason.is_none() {
        return None;
    }
    let fetched_at = object
        .get("fetched_at")
        .and_then(parse_timestamp)
        .or(Some(now));
    let plan_usage = object
        .get("plan_usage")
        .filter(|value| value.is_object())
        .cloned();
    Some(UsageSnapshot {
        provider: provider_name,
        source: bounded_string(object.get("source"), MAX_LABEL_CHARS)
            .unwrap_or_else(|| "plugin_usage_hook".to_owned()),
        title: bounded_string(object.get("title"), MAX_LABEL_CHARS)
            .unwrap_or_else(|| "Account limits".to_owned()),
        plan: bounded_string(object.get("plan"), MAX_LABEL_CHARS),
        fetched_at,
        windows,
        details,
        unavailable_reason,
        identity: bounded_string(object.get("identity"), MAX_LABEL_CHARS),
        plan_usage,
    })
}

/// Aggregate hook results in plugin order: the first valid snapshot wins, results are bounded,
/// and malformed entries are skipped (a hook raising is isolated by the host before results land
/// here).
pub fn aggregate_hook_results(
    results: &[Value],
    provider: &str,
    now: f64,
) -> Option<UsageSnapshot> {
    results
        .iter()
        .take(MAX_HOOK_RESULTS)
        .find_map(|result| parse_hook_snapshot(result, provider, now))
}

/// Fetch and aggregate via an injected hook runner.
pub async fn fetch_hook_snapshot(
    runner: &dyn AccountUsageHookRunner,
    provider: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
    now: f64,
) -> Result<Option<UsageSnapshot>, String> {
    let results = runner
        .fetch_account_usage(provider, base_url, api_key)
        .await?;
    Ok(aggregate_hook_results(&results, provider, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_hook_snapshot_fields_and_bounds_lists() {
        let payload = json!({
            "provider": "plugin-usage",
            "source": "plugin_usage_api",
            "title": "Plugin limits",
            "plan": "Team",
            "windows": [
                {"label": " Weekly ", "used_percent": "42.5", "resets_at": "2030-01-01T00:00:00Z", "scope": "account"},
                {"label": "Opus week", "used_percent": 10, "scope": "model", "detail": "detail line"},
                {"label": "", "used_percent": 1},
                {"label": "bad percent", "used_percent": "nope"}
            ],
            "details": ["line one", "  ", 42],
            "identity": "fp:abc"
        });
        let snapshot = parse_hook_snapshot(&payload, "plugin-usage", 1_000.0).unwrap();
        assert_eq!(snapshot.provider, "plugin-usage");
        assert_eq!(snapshot.source, "plugin_usage_api");
        assert_eq!(snapshot.plan.as_deref(), Some("Team"));
        assert_eq!(snapshot.fetched_at, Some(1_000.0));
        assert_eq!(snapshot.identity.as_deref(), Some("fp:abc"));
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.windows[0].label, "Weekly");
        assert_eq!(snapshot.windows[0].used_percent, Some(42.5));
        assert!(snapshot.windows[0].resets_at.is_some());
        assert_eq!(snapshot.windows[1].scope, "model");
        assert_eq!(snapshot.windows[2].used_percent, None);
        assert_eq!(snapshot.details, ["line one"]);
        assert_eq!(
            parse_hook_snapshot(
                &json!({"snapshot": {"windows": [{"label": "Session", "used_percent": 1}]}}),
                "x",
                2.0
            )
            .unwrap()
            .provider,
            "x"
        );
        assert!(parse_hook_snapshot(&json!({}), "x", 2.0).is_none());
        assert!(parse_hook_snapshot(&json!(null), "x", 2.0).is_none());
    }

    #[test]
    fn aggregation_is_bounded_and_selects_first_valid_snapshot() {
        let mut results = vec![json!({"details": []}); MAX_HOOK_RESULTS];
        results.insert(
            1,
            json!({
                "provider": "plugin-usage",
                "windows": [{"label": "Session", "used_percent": 55.0}]
            }),
        );
        let snapshot = aggregate_hook_results(&results, "plugin-usage", 5.0).unwrap();
        assert_eq!(snapshot.windows[0].used_percent, Some(55.0));
        // A valid snapshot past the result bound is not inspected.
        let mut late = vec![json!({}); MAX_HOOK_RESULTS];
        late.push(json!({"windows": [{"label": "Session", "used_percent": 99.0}]}));
        assert!(aggregate_hook_results(&late, "plugin-usage", 5.0).is_none());

        let mut overflowing = json!({
            "provider": "plugin-usage",
            "windows": (0..(MAX_HOOK_WINDOWS + 5))
                .map(|index| json!({"label": format!("w{index}"), "used_percent": 1.0}))
                .collect::<Vec<_>>()
        });
        overflowing["details"] = json!(
            (0..(MAX_HOOK_DETAILS + 3))
                .map(|i| format!("d{i}"))
                .collect::<Vec<_>>()
        );
        let parsed = parse_hook_snapshot(&overflowing, "plugin-usage", 1.0).unwrap();
        assert_eq!(parsed.windows.len(), MAX_HOOK_WINDOWS);
        assert_eq!(parsed.details.len(), MAX_HOOK_DETAILS);
    }

    struct FakeRunner {
        results: Vec<Value>,
    }

    #[async_trait]
    impl AccountUsageHookRunner for FakeRunner {
        async fn fetch_account_usage(
            &self,
            _provider: &str,
            _base_url: Option<&str>,
            _api_key: Option<&str>,
        ) -> Result<Vec<Value>, String> {
            Ok(self.results.clone())
        }
    }

    #[tokio::test]
    async fn fetch_hook_snapshot_uses_injected_runner() {
        let runner = FakeRunner {
            results: vec![json!({
                "provider": "plugin-usage",
                "source": "plugin_usage_api",
                "windows": [{"label": "Weekly", "used_percent": 20}]
            })],
        };
        let snapshot = fetch_hook_snapshot(&runner, "plugin-usage", None, None, 10.0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.windows[0].label, "Weekly");
    }
}
