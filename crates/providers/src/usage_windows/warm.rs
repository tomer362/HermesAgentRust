//! Background account-usage refresh / cache warming (`agent/account_usage_cache.py`).
//!
//! Usage-window APIs are never called on the picker/read path. A warmer claims one refresh per
//! provider (or per pooled credential identity), throttled to [`USAGE_REFRESH_AFTER_SECONDS`]
//! for successes and failures alike, runs the injected [`UsageFetcher`] on the injected
//! [`BackgroundWorker`], and persists snapshots to the profile cache under the shared cache
//! lock. Per-credential fetches land only in that account's slot, never the provider-wide gauge.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use hermes_runtime::clock::{Clock, SystemClock};

use crate::background::{BackgroundWorker, ThreadWorker};

use super::fetch::BuiltinUsageFetcher;
use super::{UsageSnapshot, load_usage_cache, update_usage_cache};

/// A picker opened again within this long reuses what it has; failure or empty fetches still
/// count as a try so dead credentials are not re-asked on every open.
pub const USAGE_REFRESH_AFTER_SECONDS: f64 = 120.0;

/// One provider/credential fetch request. `Debug` never prints the API key.
#[derive(Clone, PartialEq, Eq)]
pub struct UsageWarmRequest {
    pub provider: String,
    pub identity_id: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub read_only: bool,
}

impl UsageWarmRequest {
    pub fn provider(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            identity_id: None,
            base_url: None,
            api_key: None,
            read_only: false,
        }
    }

    pub fn entry(
        provider: impl Into<String>,
        identity_id: impl Into<String>,
        base_url: Option<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            identity_id: Some(identity_id.into()),
            base_url,
            api_key: Some(api_key.into()),
            read_only: true,
        }
    }
}

impl std::fmt::Debug for UsageWarmRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UsageWarmRequest")
            .field("provider", &self.provider)
            .field("identity_id", &self.identity_id)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("read_only", &self.read_only)
            .finish()
    }
}

/// Injectable account-usage fetch implementation. Production uses [`BuiltinUsageFetcher`];
/// tests inject deterministic fakes.
pub trait UsageFetcher: Send + Sync {
    fn fetch(&self, request: &UsageWarmRequest, now: f64) -> Result<Option<UsageSnapshot>, String>;
}

/// Whether a provider has a built-in account-usage fetcher.
pub fn has_builtin_account_usage(provider: &str) -> bool {
    matches!(
        crate::catalog::normalize_provider(provider).as_str(),
        "openai-codex" | "anthropic" | "openrouter" | "nous" | "opencode-go"
    )
}

/// Whether a provider can report usage windows at all: a built-in fetcher or a registered
/// plugin model-provider profile (`account_usage_cache.has_account_usage`).
pub fn has_account_usage(provider: &str) -> bool {
    has_builtin_account_usage(provider) || crate::registry::plugin_profile(provider).is_some()
}

#[derive(Default)]
struct WarmState {
    last_try: BTreeMap<String, f64>,
    in_flight: BTreeSet<String>,
    started: BTreeMap<String, f64>,
}

struct RefreshGuard {
    state: Arc<UsageWarmer>,
    keys: Vec<String>,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        let mut warm = self
            .state
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in &self.keys {
            warm.in_flight.remove(key);
        }
    }
}

/// Single-flight, throttled, cache-persisting account-usage warmer with injectable fetch/clock/
/// worker seams.
pub struct UsageWarmer {
    profile_root: PathBuf,
    fetcher: Arc<dyn UsageFetcher>,
    /// Optional plugin/profile hook fallback for providers without a built-in fetcher; built-in
    /// providers always take precedence (`fetch_account_usage_prefers_builtin_fetcher_over_profile`).
    hook_fetcher: Option<Arc<dyn UsageFetcher>>,
    clock: Arc<dyn Clock>,
    worker: Arc<dyn BackgroundWorker>,
    state: Mutex<WarmState>,
}

impl UsageWarmer {
    pub fn new(
        profile_root: impl Into<PathBuf>,
        fetcher: Arc<dyn UsageFetcher>,
        clock: Arc<dyn Clock>,
        worker: Arc<dyn BackgroundWorker>,
    ) -> Self {
        Self {
            profile_root: profile_root.into(),
            fetcher,
            hook_fetcher: None,
            clock,
            worker,
            state: Mutex::new(WarmState::default()),
        }
    }

    /// Attach the plugin/profile hook fetcher used for providers without a built-in fetcher.
    pub fn with_hook_fetcher(mut self, fetcher: Arc<dyn UsageFetcher>) -> Self {
        self.hook_fetcher = Some(fetcher);
        self
    }

    fn fetch(&self, request: &UsageWarmRequest, now: f64) -> Result<Option<UsageSnapshot>, String> {
        if has_builtin_account_usage(&request.provider) {
            return self.fetcher.fetch(request, now);
        }
        if let Some(hook) = &self.hook_fetcher {
            return hook.fetch(request, now);
        }
        self.fetcher.fetch(request, now)
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    fn claim_key(provider: &str, identity: Option<&str>) -> String {
        format!(
            "{}\0{}",
            provider.trim().to_ascii_lowercase(),
            identity.unwrap_or("").trim()
        )
    }

    fn slot_key(provider: &str, identity: Option<&str>, base_url: Option<&str>) -> String {
        format!(
            "{}\0{}\0{}",
            provider.trim().to_ascii_lowercase(),
            identity.unwrap_or("").trim(),
            base_url.unwrap_or("").trim().trim_end_matches('/')
        )
    }

    fn claim_refresh(&self, provider: &str, identity: Option<&str>, now: f64) -> Option<String> {
        let key = Self::claim_key(provider, identity);
        let mut warm = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warm.in_flight.contains(&key) {
            return None;
        }
        if warm
            .last_try
            .get(&key)
            .is_some_and(|last| now - *last < USAGE_REFRESH_AFTER_SECONDS)
        {
            return None;
        }
        warm.in_flight.insert(key.clone());
        warm.last_try.insert(key.clone(), now);
        Some(key)
    }

    fn remembered_provider_snapshot(&self, provider: &str, now: f64) -> Option<UsageSnapshot> {
        load_usage_cache(&self.profile_root)
            .provider(provider)
            .filter(|snapshot| !super::snapshot_is_stale(Some(snapshot), now))
            .cloned()
    }

    /// Cached (fresh) provider-wide snapshot without any fetch.
    pub fn cached_provider(&self, provider: &str) -> Option<UsageSnapshot> {
        self.remembered_provider_snapshot(provider, self.clock.now())
    }

    /// Cached (fresh) per-account snapshot without any fetch.
    pub fn cached_account(&self, provider: &str, identity: &str) -> Option<UsageSnapshot> {
        let now = self.clock.now();
        load_usage_cache(&self.profile_root)
            .account(provider, identity)
            .filter(|snapshot| !super::snapshot_is_stale(Some(snapshot), now))
            .cloned()
    }

    #[allow(clippy::too_many_arguments)]
    fn remember_account_usage(
        &self,
        provider: &str,
        snapshot: Option<&UsageSnapshot>,
        identity_id: Option<&str>,
        base_url: Option<&str>,
        started: f64,
    ) {
        let provider = provider.trim().to_ascii_lowercase();
        let Some(snapshot) = snapshot else {
            return;
        };
        if provider.is_empty() || snapshot.windows.is_empty() {
            return;
        }
        let mut stored = snapshot.clone();
        if stored.provider.is_empty() {
            stored.provider = provider.clone();
        }
        if stored.fetched_at.is_none() {
            stored.fetched_at = Some(started);
        }
        // (account identity, is legacy provider slot)
        let mut targets: Vec<(Option<String>, bool)> = Vec::new();
        match identity_id {
            None => {
                targets.push((None, true));
                if let Some(identity) = stored.identity.clone() {
                    targets.push((Some(identity), false));
                }
            }
            Some(identity_id) => {
                let identity = stored
                    .identity
                    .clone()
                    .filter(|identity| !identity.trim().is_empty())
                    .unwrap_or_else(|| identity_id.to_owned());
                if !identity.trim().is_empty() {
                    targets.push((Some(identity), false));
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        let accepted: Vec<(Option<String>, bool)> = {
            let mut warm = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut accepted = Vec::new();
            for (identity, legacy) in targets {
                let slot = if legacy {
                    Self::slot_key(&provider, None, base_url)
                } else {
                    Self::slot_key(&provider, identity.as_deref(), None)
                };
                if warm
                    .started
                    .get(&slot)
                    .is_some_and(|previous| *previous > started)
                {
                    continue;
                }
                warm.started.insert(slot, started);
                accepted.push((identity, legacy));
            }
            accepted
        };
        if accepted.is_empty() {
            return;
        }
        update_usage_cache(&self.profile_root, |cache| {
            for (identity, legacy) in accepted {
                if legacy {
                    cache.insert_provider(&provider, stored.clone());
                } else if let Some(identity) = identity {
                    cache.insert_account(&provider, &identity, stored.clone());
                }
            }
        });
    }

    /// Background-refresh the provider-wide (legacy) slot for each provider not tried within the
    /// refresh throttle. Returns the number of workers started.
    pub fn refresh_providers_async(self: &Arc<Self>, providers: &[String]) -> usize {
        let now = self.clock.now();
        let mut seen = BTreeSet::new();
        let mut started = 0usize;
        for provider in providers {
            let provider = provider.trim().to_ascii_lowercase();
            if provider.is_empty() || !seen.insert(provider.clone()) {
                continue;
            }
            let Some(key) = self.claim_refresh(&provider, None, now) else {
                continue;
            };
            let state = Arc::clone(self);
            let task_provider = provider.clone();
            let request = UsageWarmRequest::provider(task_provider.clone());
            let spawned = self.worker.spawn(
                "hermes-account-usage-refresh",
                Box::new(move || {
                    let _guard = RefreshGuard {
                        state: Arc::clone(&state),
                        keys: vec![key],
                    };
                    let fetch_started = state.clock.now();
                    let result = state.fetch(&request, fetch_started);
                    if let Ok(Some(snapshot)) = result {
                        state.remember_account_usage(
                            &task_provider,
                            Some(&snapshot),
                            None,
                            None,
                            fetch_started,
                        );
                    }
                }),
            );
            if spawned {
                started += 1;
            } else {
                let key = Self::claim_key(&provider, None);
                let mut warm = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                warm.in_flight.remove(&key);
                warm.last_try.remove(&key);
            }
        }
        started
    }

    /// Background-refresh per-credential usage slots. One worker fetches all due entries
    /// serially; read-only fetches never rotate/refresh credentials and are throttled per slot.
    pub fn refresh_entries_async(self: &Arc<Self>, requests: &[UsageWarmRequest]) -> bool {
        let now = self.clock.now();
        let mut due: Vec<(UsageWarmRequest, String)> = Vec::new();
        for request in requests {
            let provider = request.provider.trim().to_ascii_lowercase();
            let identity = request.identity_id.as_deref().map(str::trim).unwrap_or("");
            let has_key = request
                .api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty());
            if provider.is_empty() || identity.is_empty() || !has_key {
                continue;
            }
            let Some(key) = self.claim_refresh(&provider, Some(identity), now) else {
                continue;
            };
            let mut normalized = request.clone();
            normalized.provider = provider;
            normalized.read_only = true;
            due.push((normalized, key));
        }
        if due.is_empty() {
            return false;
        }
        let state = Arc::clone(self);
        let keys: Vec<String> = due.iter().map(|(_, key)| key.clone()).collect();
        let fallback_keys = keys.clone();
        let spawned = self.worker.spawn(
            "hermes-account-usage-refresh",
            Box::new(move || {
                let _guard = RefreshGuard {
                    state: Arc::clone(&state),
                    keys: fallback_keys,
                };
                for (request, key) in due {
                    let fetch_started = state.clock.now();
                    let result = state.fetch(&request, fetch_started);
                    if let Ok(Some(snapshot)) = result {
                        state.remember_account_usage(
                            &request.provider,
                            Some(&snapshot),
                            request.identity_id.as_deref(),
                            request.base_url.as_deref(),
                            fetch_started,
                        );
                    }
                    state
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .in_flight
                        .remove(&key);
                }
            }),
        );
        if !spawned {
            let mut warm = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in &keys {
                warm.in_flight.remove(key);
                warm.last_try.remove(key);
            }
        }
        spawned
    }
}

fn global_warmer(profile_root: &Path) -> Arc<UsageWarmer> {
    static WARMERS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<UsageWarmer>>>> = OnceLock::new();
    let mut map = WARMERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(map.entry(profile_root.to_path_buf()).or_insert_with(|| {
        Arc::new(UsageWarmer::new(
            profile_root,
            Arc::new(BuiltinUsageFetcher::with_http(profile_root)),
            Arc::new(SystemClock),
            Arc::new(ThreadWorker),
        ))
    }))
}

/// Process-level background provider-wide usage refresh for a profile.
pub fn refresh_usage_for_profile(profile_root: &Path, providers: &[String]) -> usize {
    let warmer = global_warmer(profile_root);
    warmer.refresh_providers_async(providers)
}

/// Process-level warmer for a profile (for callers that need injectable state or cache reads).
pub fn global_usage_warmer(profile_root: &Path) -> Arc<UsageWarmer> {
    global_warmer(profile_root)
}

/// Process-level background per-credential usage refresh for a profile.
pub fn refresh_usage_entries_for_profile(
    profile_root: &Path,
    requests: &[UsageWarmRequest],
) -> bool {
    let warmer = global_warmer(profile_root);
    warmer.refresh_entries_async(requests)
}

/// Build per-credential refresh requests for stored multi-entry credential pools. Single-entry or
/// unpooled providers stay on the legacy provider-wide path.
pub fn pooled_usage_requests(profile_root: &Path) -> (Vec<String>, Vec<UsageWarmRequest>) {
    let mut providers = Vec::new();
    let mut requests = Vec::new();
    let keys = crate::pool::Pool::stored_keys(profile_root).unwrap_or_default();
    for key in keys {
        let canonical = crate::catalog::normalize_provider(&key);
        if !has_account_usage(&canonical) {
            continue;
        }
        let Ok(pool) = crate::pool::Pool::load(
            profile_root,
            &key,
            crate::pool::Strategy::for_profile(profile_root, &canonical),
        ) else {
            continue;
        };
        let live: Vec<_> = pool
            .entries()
            .iter()
            .filter(|entry| entry.last_status.as_deref() != Some(crate::pool::STATUS_DEAD))
            .collect();
        if live.len() >= 2 {
            for entry in live {
                let token = entry.runtime_key().trim();
                if token.is_empty() {
                    continue;
                }
                let identity = super::account_identity(&canonical, token, entry.id.as_str());
                let base_url = entry
                    .inference_base_url
                    .clone()
                    .or_else(|| entry.base_url.clone());
                requests.push(UsageWarmRequest::entry(
                    canonical.clone(),
                    identity,
                    base_url,
                    token,
                ));
            }
            providers.push(canonical);
        } else if !pool.is_empty() {
            providers.push(canonical);
        }
    }
    providers.sort();
    providers.dedup();
    (providers, requests)
}
