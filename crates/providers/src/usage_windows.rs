//! Cached account usage windows for model-picker surfaces (`agent/account_usage_cache.py`).
//!
//! Usage windows come from provider APIs; picker/read paths must never wait on the network. This
//! module reads/writes a per-profile cache (`<profile>/cache/account_usage.json`) of snapshots
//! shaped like `hermes usage --json` (`provider`, `source`, `title`, `plan`, `fetched_at`,
//! `windows`, `details`, `unavailable_reason`), accepts per-account snapshots under
//! `<provider>.accounts`, identifies pooled credentials without exposing secrets (`fp:<hash>` /
//! `codex:<account>:<sub>`), and applies the upstream 15-minute staleness bound.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub mod fetch;
pub mod hooks;
pub mod nous;
pub mod warm;

/// A snapshot older than this renders as unknown instead of a confident gauge.
pub const SNAPSHOT_STALE_AFTER_SECONDS: f64 = 15.0 * 60.0;
/// A window at or above this percent is exhausted.
pub const EXHAUSTED_WINDOW_PERCENT: f64 = 100.0;

/// One usage-limit window (`AccountUsageWindow`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    pub used_percent: Option<f64>,
    pub resets_at: Option<String>,
    pub scope: String,
    pub detail: Option<String>,
}

impl UsageWindow {
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "used_percent": self.used_percent,
            "resets_at": self.resets_at,
            "scope": self.scope,
            "detail": self.detail,
        })
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if label.is_empty() {
            return None;
        }
        let used_percent = match object.get("used_percent") {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|value| value.is_finite());
        let scope = object
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .unwrap_or("account")
            .to_owned();
        let resets_at = object
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let detail = object
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.is_empty());
        Some(Self {
            label,
            used_percent,
            resets_at,
            scope,
            detail,
        })
    }
}

/// Parsed account-usage snapshot (`AccountUsageSnapshot` subset).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageSnapshot {
    pub provider: String,
    pub source: String,
    pub title: String,
    pub plan: Option<String>,
    pub fetched_at: Option<f64>,
    pub windows: Vec<UsageWindow>,
    pub details: Vec<String>,
    pub unavailable_reason: Option<String>,
    pub identity: Option<String>,
    /// Optional window-plan payload (`plan_usage`) passed through verbatim.
    pub plan_usage: Option<Value>,
}

impl UsageSnapshot {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("provider".to_owned(), Value::String(self.provider.clone()));
        object.insert("source".to_owned(), Value::String(self.source.clone()));
        object.insert(
            "title".to_owned(),
            Value::String(if self.title.is_empty() {
                "Account limits".to_owned()
            } else {
                self.title.clone()
            }),
        );
        object.insert(
            "plan".to_owned(),
            self.plan.clone().map_or(Value::Null, Value::String),
        );
        object.insert(
            "fetched_at".to_owned(),
            self.fetched_at
                .map_or(Value::Null, |epoch| Value::String(epoch_to_iso(epoch))),
        );
        object.insert(
            "windows".to_owned(),
            Value::Array(self.windows.iter().map(UsageWindow::to_json).collect()),
        );
        object.insert(
            "details".to_owned(),
            Value::Array(self.details.iter().cloned().map(Value::String).collect()),
        );
        object.insert(
            "unavailable_reason".to_owned(),
            self.unavailable_reason
                .clone()
                .map_or(Value::Null, Value::String),
        );
        if let Some(identity) = &self.identity {
            object.insert("identity".to_owned(), Value::String(identity.clone()));
        }
        if let Some(plan_usage) = &self.plan_usage {
            object.insert("plan_usage".to_owned(), plan_usage.clone());
        }
        Value::Object(object)
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let string = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let provider = string("provider").unwrap_or_default();
        let windows = object
            .get("windows")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(UsageWindow::from_json).collect())
            .unwrap_or_default();
        let details = object
            .get("details")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            provider,
            source: string("source").unwrap_or_default(),
            title: string("title").unwrap_or_else(|| "Account limits".to_owned()),
            plan: string("plan"),
            fetched_at: object.get("fetched_at").and_then(parse_timestamp),
            windows,
            details,
            unavailable_reason: string("unavailable_reason"),
            identity: string("identity"),
            plan_usage: object
                .get("plan_usage")
                .cloned()
                .filter(|value| !value.is_null()),
        })
    }
}

/// Parse epoch seconds or an ISO-8601 timestamp (`_parse_dt`).
pub fn parse_timestamp(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|number| number.is_finite()),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            if let Ok(number) = text.parse::<f64>() {
                return number.is_finite().then_some(number);
            }
            let normalized = if let Some(stripped) = text.strip_suffix('Z') {
                format!("{stripped}+00:00")
            } else {
                text.to_owned()
            };
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&normalized) {
                return Some(parsed.timestamp_millis() as f64 / 1000.0);
            }
            for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"] {
                if let Ok(parsed) = NaiveDateTime::parse_from_str(&normalized, format) {
                    return Some(
                        DateTime::<Utc>::from_naive_utc_and_offset(parsed, Utc).timestamp_millis()
                            as f64
                            / 1000.0,
                    );
                }
            }
            None
        }
        _ => None,
    }
}

/// Format epoch seconds as RFC3339 UTC (`isoformat`).
pub fn epoch_to_iso(epoch: f64) -> String {
    DateTime::<Utc>::from_timestamp_millis((epoch * 1000.0).round() as i64)
        .map(|stamp| {
            if stamp.timestamp_subsec_micros() == 0 {
                stamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
            } else {
                stamp.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
            }
        })
        .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".to_owned())
}

/// `<profile>/cache/account_usage.json`.
pub fn usage_cache_path(profile_root: &Path) -> PathBuf {
    profile_root.join("cache").join("account_usage.json")
}

/// Snapshots parsed from the profile cache; provider-level snapshots and per-account snapshots
/// are both keyed in `snapshots` (accounts use `provider\0identity`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageCache {
    pub snapshots: BTreeMap<String, UsageSnapshot>,
}

impl UsageCache {
    pub fn provider(&self, provider: &str) -> Option<&UsageSnapshot> {
        self.snapshots.get(&provider.trim().to_ascii_lowercase())
    }

    pub fn account(&self, provider: &str, identity: &str) -> Option<&UsageSnapshot> {
        let provider = provider.trim().to_ascii_lowercase();
        self.snapshots
            .get(&format!("{provider}\0{identity}"))
            .or_else(|| self.snapshots.get(&format!("{provider}:{identity}")))
    }

    pub fn insert_provider(&mut self, provider: &str, snapshot: UsageSnapshot) {
        self.snapshots
            .insert(provider.trim().to_ascii_lowercase(), snapshot);
    }

    pub fn insert_account(&mut self, provider: &str, identity: &str, snapshot: UsageSnapshot) {
        self.snapshots.insert(
            format!("{}\0{}", provider.trim().to_ascii_lowercase(), identity),
            snapshot,
        );
    }

    fn parse_value(value: &Value) -> Self {
        let mut cache = Self::default();
        let Some(object) = value.as_object() else {
            return cache;
        };
        let providers = object
            .get("providers")
            .and_then(Value::as_object)
            .unwrap_or(object);
        for (key, entry) in providers {
            let provider = key.trim().to_ascii_lowercase();
            if provider.is_empty() {
                continue;
            }
            let has_provider_snapshot = [
                "windows",
                "details",
                "fetched_at",
                "source",
                "unavailable_reason",
                "plan_usage",
            ]
            .iter()
            .any(|field| entry.get(*field).is_some());
            if has_provider_snapshot && let Some(mut snapshot) = UsageSnapshot::from_json(entry) {
                if snapshot.provider.is_empty() {
                    snapshot.provider = provider.clone();
                }
                cache.snapshots.insert(provider.clone(), snapshot);
            }
            if let Some(accounts) = entry.get("accounts").and_then(Value::as_object) {
                for (identity, account_value) in accounts {
                    let mut parse_value = account_value.clone();
                    if let Some(object) = parse_value.as_object_mut() {
                        object
                            .entry("provider".to_owned())
                            .or_insert_with(|| Value::String(provider.clone()));
                    }
                    if let Some(account) = UsageSnapshot::from_json(&parse_value) {
                        cache.insert_account(&provider, identity, account);
                    }
                }
            }
            // Top-level `provider:identity` keys are also accepted.
            if key.contains(':')
                && let Some((prefix, identity)) = key.split_once(':')
                && !prefix.trim().is_empty()
                && !identity.trim().is_empty()
                && UsageSnapshot::from_json(entry).is_some()
            {
                // Kept under the composite key by the insert above; ensure account lookup works.
                let mut snapshot_value = entry.clone();
                if let Some(object) = snapshot_value.as_object_mut() {
                    object
                        .entry("provider".to_owned())
                        .or_insert_with(|| Value::String(prefix.to_owned()));
                }
                if let Some(snapshot) = UsageSnapshot::from_json(&snapshot_value) {
                    cache.insert_account(prefix, identity, snapshot);
                }
            }
        }
        cache
    }
}

/// Read the profile's usage snapshot cache; missing/malformed files yield an empty cache.
pub fn load_usage_cache(profile_root: &Path) -> UsageCache {
    let _guard = usage_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    load_usage_cache_unlocked(profile_root)
}

fn usage_cache_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn load_usage_cache_unlocked(profile_root: &Path) -> UsageCache {
    let Ok(text) = std::fs::read_to_string(usage_cache_path(profile_root)) else {
        return UsageCache::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return UsageCache::default();
    };
    UsageCache::parse_value(&value)
}

/// Persist a [`UsageCache`] atomically to the profile cache path.
pub fn save_usage_cache(profile_root: &Path, cache: &UsageCache) -> bool {
    let _guard = usage_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    save_usage_cache_unlocked(profile_root, cache)
}

/// Read-modify-write the profile cache under the shared lock so concurrent background warming
/// and foreground fetches cannot drop each other's snapshots.
pub fn update_usage_cache(profile_root: &Path, update: impl FnOnce(&mut UsageCache)) -> bool {
    let _guard = usage_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cache = load_usage_cache_unlocked(profile_root);
    update(&mut cache);
    save_usage_cache_unlocked(profile_root, &cache)
}

fn save_usage_cache_unlocked(profile_root: &Path, cache: &UsageCache) -> bool {
    let path = usage_cache_path(profile_root);
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    let mut providers = Map::new();
    let mut account_groups: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (key, snapshot) in &cache.snapshots {
        if let Some((provider, identity)) = key.split_once('\0') {
            account_groups
                .entry(provider.to_owned())
                .or_default()
                .insert(identity.to_owned(), snapshot.to_json());
        } else {
            let mut value = snapshot.to_json();
            if let Some(object) = value.as_object_mut() {
                object.insert("provider".to_owned(), Value::String(key.clone()));
            }
            providers.insert(key.clone(), value);
        }
    }
    for (provider, accounts) in account_groups {
        let entry = providers
            .entry(provider)
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(object) = entry.as_object_mut() {
            object.insert("accounts".to_owned(), Value::Object(accounts));
        }
    }
    let document = json!({"providers": providers});
    if serde_json::to_writer_pretty(&mut file, &document).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = &mut file;
    file.persist(&path).is_ok()
}

/// Parse a raw cache document directly (tests / injected callers).
pub fn parse_usage_cache(value: &Value) -> UsageCache {
    UsageCache::parse_value(value)
}

/// `snapshot_is_stale`: missing/invalid/unparseable or older than 15 minutes.
pub fn snapshot_is_stale(snapshot: Option<&UsageSnapshot>, now: f64) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    let Some(fetched_at) = snapshot.fetched_at else {
        return true;
    };
    let age = now - fetched_at;
    !(0.0..=SNAPSHOT_STALE_AFTER_SECONDS).contains(&age)
}

/// Wire windows for a snapshot (`_wire_windows`): only numeric gauges.
pub fn wire_windows(snapshot: Option<&UsageSnapshot>, now: f64) -> Vec<Value> {
    if snapshot_is_stale(snapshot, now) {
        return Vec::new();
    }
    snapshot
        .map(|snapshot| {
            snapshot
                .windows
                .iter()
                .filter(|window| window.used_percent.is_some())
                .map(|window| {
                    json!({
                        "label": window.label,
                        "used_percent": window.used_percent,
                        "resets_at": window.resets_at,
                        "scope": window.scope,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Stable non-secret account identity for one pooled credential
/// (`account_usage_cache._identity_id_for`).
pub fn account_identity(provider: &str, token: &str, entry_id: &str) -> String {
    let token = token.trim();
    if token.is_empty() {
        return format!("entry:{entry_id}");
    }
    if provider.trim().eq_ignore_ascii_case("openai-codex")
        && let Some(principal) = codex_principal_identity(token)
    {
        return principal;
    }
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("fp:{hex}")
}

pub(crate) fn codex_principal_identity(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let sub = claims
        .get("sub")
        .or_else(|| claims.get("email"))
        .and_then(Value::as_str)?
        .trim();
    let account_id = claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .or_else(|| claims.get("chatgpt_account_id"))
        .and_then(Value::as_str)?
        .trim();
    if sub.is_empty() || account_id.is_empty() {
        return None;
    }
    Some(format!("codex:{account_id}:{sub}"))
}

/// Latest reset time among exhausted account-scoped windows, as RFC3339.
pub fn exhausted_account_reset(snapshot: Option<&UsageSnapshot>, now: f64) -> Option<String> {
    let snapshot = snapshot?;
    if snapshot_is_stale(Some(snapshot), now) {
        return None;
    }
    let mut resets: Vec<(f64, String)> = snapshot
        .windows
        .iter()
        .filter(|window| {
            window.scope == "account"
                && window
                    .used_percent
                    .is_some_and(|used| used >= EXHAUSTED_WINDOW_PERCENT)
        })
        .filter_map(|window| {
            let raw = window.resets_at.as_deref()?;
            let epoch = parse_timestamp(&Value::String(raw.to_owned()))?;
            Some((
                epoch,
                window
                    .resets_at
                    .clone()
                    .unwrap_or_else(|| epoch_to_iso(epoch)),
            ))
        })
        .collect();
    resets.sort_by(|a, b| a.0.total_cmp(&b.0));
    resets.pop().map(|(_, text)| text)
}

/// Maximum of account-scoped resets across an account entry (used for summary rows).
pub fn account_window_exhausted(snapshot: Option<&UsageSnapshot>, now: f64) -> bool {
    snapshot.is_some_and(|snapshot| {
        !snapshot_is_stale(Some(snapshot), now)
            && snapshot.windows.iter().any(|window| {
                window.scope == "account"
                    && window
                        .used_percent
                        .is_some_and(|used| used >= EXHAUSTED_WINDOW_PERCENT)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trips_provider_and_account_snapshots() {
        let root = tempfile::tempdir().unwrap();
        let mut cache = UsageCache::default();
        cache.insert_provider(
            "openrouter",
            UsageSnapshot {
                provider: "openrouter".to_owned(),
                source: "test".to_owned(),
                title: "Account limits".to_owned(),
                fetched_at: Some(1_000.0),
                windows: vec![UsageWindow {
                    label: "Current session".to_owned(),
                    used_percent: Some(42.0),
                    resets_at: Some("2026-01-01T00:00:00+00:00".to_owned()),
                    scope: "account".to_owned(),
                    detail: None,
                }],
                ..UsageSnapshot::default()
            },
        );
        cache.insert_account(
            "anthropic",
            "fp:abc",
            UsageSnapshot {
                provider: "anthropic".to_owned(),
                source: "test".to_owned(),
                title: "Account limits".to_owned(),
                fetched_at: Some(1_000.0),
                windows: vec![UsageWindow {
                    label: "Weekly".to_owned(),
                    used_percent: Some(100.0),
                    resets_at: Some("2026-01-02T00:00:00+00:00".to_owned()),
                    scope: "account".to_owned(),
                    detail: None,
                }],
                ..UsageSnapshot::default()
            },
        );
        assert!(save_usage_cache(root.path(), &cache));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(usage_cache_path(root.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let loaded = load_usage_cache(root.path());
        assert_eq!(
            loaded.provider("openrouter").unwrap().windows[0].used_percent,
            Some(42.0)
        );
        let account = loaded.account("anthropic", "fp:abc").unwrap();
        assert_eq!(account.windows[0].used_percent, Some(100.0));
        assert!(!snapshot_is_stale(Some(account), 1_100.0));
        assert!(snapshot_is_stale(Some(account), 2_000.0));
        assert_eq!(
            exhausted_account_reset(Some(account), 1_100.0).as_deref(),
            Some("2026-01-02T00:00:00+00:00")
        );
    }

    #[test]
    fn parses_simple_provider_map_and_identities_are_non_secret() {
        let cache = parse_usage_cache(&json!({
            "openrouter": {
                "source": "test",
                "fetched_at": 1000,
                "windows": [{"label": "API key quota", "used_percent": 50, "scope": "account"}]
            }
        }));
        assert_eq!(
            cache.provider("openrouter").unwrap().windows[0].label,
            "API key quota"
        );
        let identity = account_identity("openrouter", "tok-secret", "c1");
        assert!(identity.starts_with("fp:"));
        assert!(!identity.contains("tok-secret"));
        assert_eq!(account_identity("openrouter", "", "c1"), "entry:c1");
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            r#"{"sub":"user-1","https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#,
        );
        let jwt = format!("{header}.{payload}.sig");
        assert_eq!(
            account_identity("openai-codex", &jwt, "c1"),
            "codex:acct-1:user-1"
        );
    }

    #[test]
    fn wire_windows_skip_stale_and_missing_gauges() {
        let snapshot = UsageSnapshot {
            provider: "openrouter".to_owned(),
            fetched_at: Some(1_000.0),
            windows: vec![
                UsageWindow {
                    label: "Session".to_owned(),
                    used_percent: Some(10.0),
                    resets_at: None,
                    scope: "account".to_owned(),
                    detail: None,
                },
                UsageWindow {
                    label: "Unknown".to_owned(),
                    used_percent: None,
                    resets_at: None,
                    scope: "account".to_owned(),
                    detail: None,
                },
            ],
            ..UsageSnapshot::default()
        };
        let windows = wire_windows(Some(&snapshot), 1_100.0);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["label"], "Session");
        assert!(wire_windows(Some(&snapshot), 5_000.0).is_empty());
        assert!(!account_window_exhausted(Some(&snapshot), 1_100.0));
    }
}
