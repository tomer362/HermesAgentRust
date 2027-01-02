//! Plugin `fetch_account_usage` hook dispatch (`agent/account_usage.py`).
//!
//! A plugin provider can expose account usage through the plugin host's `fetch_account_usage`
//! lifecycle hook. The host already isolates callback failures and bounds each callback with the
//! configured hook timeout; this module owns the provider-side contract: parse a JSON snapshot
//! returned by a hook (never trusting unknown shapes or unbounded lists), aggregate the bounded
//! results in plugin order, and expose an injectable runner seam for CLI/dashboard fetchers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::usage_windows::{UsageSnapshot, UsageWindow, epoch_to_iso, parse_timestamp};

use super::warm::{UsageFetcher, UsageWarmRequest};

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

/// Non-secret cause name for a failed plugin usage hook (`describe_fetch_error` bound): only
/// the leading exception/type token is kept, capped for display.
pub fn hook_error_name(text: &str) -> String {
    let head = text.trim().split(':').next().unwrap_or("").trim();
    if head.is_empty() {
        "PluginUsageHookError".to_owned()
    } else {
        head.chars().take(80).collect()
    }
}

/// Resolve credentials for one plugin provider: inferred/stored profile credentials first, then
/// the registered plugin profile's base URL and `key_env` fallback (`plugin_route_credentials`).
pub fn plugin_route_credentials(
    profile_root: &Path,
    provider: &str,
) -> (Option<String>, Option<String>) {
    let (base_url, key, _) = crate::live_catalog::catalog_credentials(profile_root, provider);
    let mut base =
        (!base_url.trim().is_empty()).then(|| base_url.trim().trim_end_matches('/').to_owned());
    let mut key = (!key.trim().is_empty()).then(|| key.trim().to_owned());
    if let Some(profile) = crate::registry::plugin_profile(provider) {
        if base.is_none() {
            base = Some(profile.base_url.clone());
        }
        if key.is_none()
            && let Some(env) = profile.key_env.as_deref()
        {
            let env_loader = hermes_config::credentials::ProfileEnv::load(profile_root);
            key = env_loader
                .resolve(env, |variable| std::env::var(variable).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
        }
    }
    (base, key)
}

fn block_on_hook_future<F>(future: F) -> Result<Vec<Value>, String>
where
    F: std::future::Future<Output = Result<Vec<Value>, String>> + Send + 'static,
{
    let run = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "PluginUsageHookError".to_owned())?;
        runtime.block_on(future)
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::Builder::new()
            .name("hermes-plugin-usage-hook".to_owned())
            .spawn(run)
            .map_err(|_| "PluginUsageHookError".to_owned())?
            .join()
            .map_err(|_| "PluginUsageHookError".to_owned())?
    } else {
        run()
    }
}

/// Blocking [`UsageFetcher`] adapter over an async [`AccountUsageHookRunner`], used as the
/// [`super::warm::UsageWarmer`] fallback for providers without a built-in usage fetcher. The
/// profile's plugin credentials resolve when a provider-wide request carries none.
pub struct HookUsageFetcher {
    profile_root: PathBuf,
    runner: Arc<dyn AccountUsageHookRunner>,
}

impl HookUsageFetcher {
    pub fn new(profile_root: impl Into<PathBuf>, runner: Arc<dyn AccountUsageHookRunner>) -> Self {
        Self {
            profile_root: profile_root.into(),
            runner,
        }
    }

    pub fn fetch_snapshot(
        &self,
        request: &UsageWarmRequest,
        now: f64,
    ) -> Result<Option<UsageSnapshot>, String> {
        let provider = request.provider.trim();
        if provider.is_empty() {
            return Ok(None);
        }
        let (resolved_base, resolved_key) = plugin_route_credentials(&self.profile_root, provider);
        let base_url = request
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or(resolved_base);
        let api_key = request
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or(resolved_key);
        let provider_owned = provider.to_owned();
        let runner = Arc::clone(&self.runner);
        let results = block_on_hook_future(async move {
            runner
                .fetch_account_usage(&provider_owned, base_url.as_deref(), api_key.as_deref())
                .await
        })?;
        Ok(aggregate_hook_results(&results, provider, now))
    }
}

impl UsageFetcher for HookUsageFetcher {
    fn fetch(&self, request: &UsageWarmRequest, now: f64) -> Result<Option<UsageSnapshot>, String> {
        self.fetch_snapshot(request, now)
    }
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
